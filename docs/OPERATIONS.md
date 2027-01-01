# Operating Leep

## Production readiness checklist

For a team self-hosting Leep. Each item links to where it is explained; tick
it when it is true of your deployment, and redo the list after an upgrade.

- [ ] **Tokens.** A tokens file is mounted (`LEEP_TOKENS_FILE`), so
  authentication is on, with one token per agent or bot, the least role it
  needs, and an `expires` ([DEPLOY.md](DEPLOY.md#authentication)). Rotation
  is practised: add, SIGHUP every server, roll out, remove, SIGHUP
  ([DEPLOY.md](DEPLOY.md#reloading-config)), and
  [LeepTokensExpiringSoon](RUNBOOKS.md#leeptokensexpiringsoon) reaches
  someone who will rotate. The `--help` of `leep`, `leep-server`,
  `leep-git` and the soak tools names the environment variables an option
  reads but never prints their values. That covers clap options only:
  `leep-mcp` has no `--help`, and `LEEP_EXTRA_HEADERS` and
  `LEEP_GITHUB_TOKEN` are read without one. Errors about a store URL, the
  CLI's errors, its `auth` messages and `leep whoami` print URLs with the
  userinfo and query values replaced (`leep auth ... --json` and
  `whoami --json` remove the userinfo, and that address does not reach a
  server whose credential was in it). Query keys are kept, so a secret put
  where a key goes is not hidden. In free text a credential is found only
  after a `scheme://`, a password of digits alone that lost its `@`
  reads as a port and is shown, and a space in a userinfo with no `:`
  before it (`postgres://SEC RET@h/db`) ends the URL there. `leep env export` prints the server in
  full by design, for `eval`. A URL inside other messages and logs may
  still be printed whole: keep credentials out of URLs where a variable or
  a file can hold them.
- [ ] **TLS and the proxy.** A TLS-terminating reverse proxy sits in front;
  `leep-server` never terminates TLS ([DEPLOY.md](DEPLOY.md)). The metrics
  port is private and not published through it ([Metrics](#metrics)). Probes
  use `/v1/health` for liveness and `/v1/ready` for rotation
  ([DEPLOY.md](DEPLOY.md#probes)), and the balancer does not count 503s with
  `Leep-Indexing` or `Leep-Refused` against a backend
  ([Indexing a large history](#indexing-a-large-history), "Balancers").
- [ ] **Backups and a restore drill.** `leep-server backup` runs on a
  schedule with `--metrics-file`, `backup-verify` weekly
  ([Schedule, retention, RPO and RTO](#schedule-retention-rpo-and-rto)), and a
  restore drill has passed on this deployment's data and runs monthly
  ([The restore drill](#the-restore-drill),
  [Cron wrappers](RUNBOOKS.md#cron-wrappers)). You know your RPO and RTO.
- [ ] **Alerts wired.** `--metrics-listen` is set and scraped, the rules in
  `deploy/prometheus/leep-alerts.yml` ([Suggested alerts](#suggested-alerts))
  are loaded with `runbook_url` pointing
  at your copy of [RUNBOOKS.md](RUNBOOKS.md), pages reach an on-call person,
  and the `leep-backup`, `leep-cron` and `leep-host` groups have their
  metrics (otherwise their `absent()` branches fire). Thresholds that depend
  on your agents, such as `LeepLandSlow`'s 25 s wait, are set for them.
- [ ] **GC schedule.** `leep-server gc` runs daily under `flock` with a
  `--fence` longer than the servers' `--request-timeout` plus clock skew
  ([Blob garbage collection](#blob-garbage-collection),
  [Cron wrappers](RUNBOOKS.md#cron-wrappers)), and its failures alert
  (`LeepGcStale`). [Changeset garbage collection](#changeset-garbage-collection)
  needs nothing scheduled yet.
- [ ] **Repack schedule (filesystem blob stores).** The server packs and
  delta-compresses new objects itself (ADR 0100, on by default:
  [Automatic delta repack](#automatic-delta-repack)); if it is turned off,
  an incremental `leep-server repack` runs nightly and after load tests or
  large imports, so loose files do not use up the volume's inodes
  ([Packing blobs](#packing-blobs)). It also consolidates its delta packs
  (ADR 0107), which drops what GC deleted from them; delta packs over
  `--auto-repack-consolidate-max-bytes` (2 GiB) still need a
  `repack --full` now and then. The blob
  volume has inodes to spare: ext4 fixes the count when the filesystem is
  made, so a dedicated blob volume gets a smaller inode ratio
  (`mkfs.ext4 -i 4096`), or blobs live in packs or `s3://`. If
  node_exporter runs, the `leep-host-inodes` alerts are loaded.
- [ ] **Upgrade steps written down.** Back up, `migrate --status` and
  `--dry-run` with the new binary, read the CHANGELOG, then roll out as
  [Upgrading](#upgrading) and [DEPLOY.md](DEPLOY.md#upgrades) describe.
  There is no downgrade except restoring the backup, and once
  `index-reviews` has run, `index-reviews --undo` first ([Format
  features](#format-features)).
- [ ] **Limits tuned for your fleet.** Per-token rate, burst and concurrency
  ([Request limits](#request-limits)); the body budget against container
  memory ([Body limits](#body-limits-and-the-in-flight-budget)); the search
  class against cores ([Expensive read limits](#expensive-read-limits));
  `--land-queue-seconds` against your agents' timeout
  ([Land admission](#land-admission)); pool and cache sizes
  ([Connection pool and caches](#connection-pool-and-caches)). With several
  servers, decide on land routing ([Several servers on one
  ref](#several-servers-on-one-ref)) and indexing mode ([Indexing a large
  history](#indexing-a-large-history)).

## Logs

`leep-server` logs with `tracing`. Choose the format with `--log-format
text|json` (env `LEEP_LOG_FORMAT`, default `text`); filter with `RUST_LOG`
(default `info`). Use `json` when a log pipeline ingests the output: one JSON
object per line. Text logs are coloured only when they go to a terminal and
`NO_COLOR` is unset or empty, so a log file or the journal holds no escape
codes; JSON logs are never coloured.

Every HTTP request produces one INFO line, `request completed`, inside a
`request` span. The span carries `method`, `route` (the matched template such
as `/v1/blobs/{hash}`, or `unmatched`), `request_id`, `status` and
`latency_ms`:

```json
{"timestamp":"...","level":"INFO","fields":{"message":"request completed","status":404,"latency_ms":0.39},"target":"leep_server::observe","span":{"method":"GET","route":"/v1/blobs/{hash}","request_id":"5f0c9e2a41d34b7a9c1e0f6b2d8a7c35","status":404,"latency_ms":0.39,"name":"request"}}
```

`request_id` is the client's `X-Request-Id` when it is 1 to 128 characters
of `A-Z a-z 0-9 . _ : / -`, else 32 random hex digits the server picks. The
charset has no space, `=` or quote, so an id cannot pose as another field,
and text logs print it quoted (`request_id="..."`). The server
answers with it in `X-Request-Id`, and every JSON error body carries it as
`request_id`, so a user's error message leads to the log line. `leep` sends
one id per invocation and prints it as the last line of an error; `leep-mcp`
sends one per tool call. A land forwarded to the server that coordinates its
ref (ADR 0056) keeps the id, so both servers log it under the same one. A
load balancer that sets `X-Request-Id` makes its logs and the server's share
the id.

Headers are never logged, so `Authorization` values cannot appear. The
authentication span (DEBUG) records the token's name, never its value.
Server-side failures additionally log an ERROR line with the error text.
A 500 answers the client with a generic message and its `request_id`, never
that text (a database or object store message can name hosts, buckets or
paths): look the id up in the log. A request that failed because the
Postgres database could not be reached or gave no connection logs a WARN,
`request failed: the database is unavailable`, with the driver's words, and
answers 503 `unavailable` (see "When the database cannot be reached" below).

## Metrics

Metrics are off by default. Start the server with `--metrics-listen <ADDR>`
(env `LEEP_METRICS_LISTEN`), for example `127.0.0.1:9187`, and scrape
`GET /metrics` (Prometheus text format). The listener is separate from the
API port, needs no token and serves nothing else but the health checks
([Probes](DEPLOY.md#probes)), so bind it to a private interface or network
and never publish it through the API's reverse proxy.
Its labels include token names (the `token` label of
`leep_requests_limited_total`, `leep_requests_in_flight` and
`leep_token_expired_requests_total`), which tell a reader who uses the
server. The address is logged at startup, with a warning when it is not a
loopback address.

Instrumentation uses the `metrics` facade, which does nothing unless a
recorder is installed; only the server binary installs one. HTTP latency is
measured until the response head is ready, not until the body is streamed.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `leep_http_requests_total` | counter | `method`, `route`, `status` | Requests handled. `route` is the matched template or `unmatched`; unknown methods are `other`. |
| `leep_connections_at_cap_total` | counter | | Connections that arrived with all `--max-connections` slots in use, and took an idle one's or waited ([Connections](#connections)). Also logged as a `WARN`, at most once a minute. |
| `leep_connections_gave_way_total` | counter | | Idle connections closed because a new one arrived with every slot in use ([Connections](#connections)). |
| `leep_http_response_body_idle_total` | counter | | Responses dropped because the client read nothing of them for `--body-idle-timeout` ([Connections](#connections)). |
| `leep_http_request_duration_seconds` | histogram | `method`, `route` | Time to produce the response head. |
| `leep_land_total` | counter | `outcome` = `landed`, `conflicts`, `exhausted`, `error` | Land calls by result. `conflicts` is a normal reply that needs client action; `exhausted` means the CAS lost every retry (HTTP 409). `error` is every other failure, including refused lands (422: unsigned, unreviewed; 400: bad ref) and unknown changesets (404), so it is not a server-health signal; count 5xx on `route=~"/v1/land|/v1/submit"` for that. |
| `leep_land_attempts` | histogram | none | CAS attempts of the batch a land was committed in (ADR 0032); above 1 means another writer of the ref won a race. |
| `leep_land_cas_losses_total` | counter | none | Lost ref compare-and-swaps, one per batch attempt that lost (races with other writers of the ref: other server instances, imports, raw ref updates; lands in one process are batched and never race each other). |
| `leep_land_duration_seconds` | histogram | none | Whole land call, including time queued, without the search that names where a conflict's deleted file went (below). |
| `leep_conflict_rename_search_seconds` | histogram | none | The search that names where a deleted file went, for a merge, rebase, land or land check that answers a delete-against-change conflict (ADR 0147). Bounded by a 500 ms budget at await points; the pairing step, once started, finishes within the rename limits. |
| `leep_conflict_rename_search_total` | counter | `outcome` = `done`, `budget` | Those searches by end: `budget` ran out and the conflicts were answered with `rename_unsearched`. A failed search is in neither. |
| `leep_land_lock_wait_seconds` | histogram | none | Time a land waited in its ref's in-process queue before its batch started (the name dates from the per-ref lock that batching replaced). |
| `leep_land_batch_size` | histogram | none | Lands taken by each batch (group commit, ADR 0032), cancelled ones excluded. 1 means no contention; under load it approaches the number of lands queued behind one batch, at most `--land-max-batch` (64). |
| `leep_pack_writes_total` | counter | none | Packs written by `put_many` (ADR 0068): land batches with at least `--land-pack-min-objects` new objects, and batched imports. About one per batch under load. |
| `leep_pack_write_objects` | histogram | none | Objects in each of those packs. |
| `leep_pack_write_bytes` | histogram | none | Bytes of each of those packs, compressed. |
| `leep_pack_write_seconds` | histogram | none | Time to sort, check, compress, write, sync and publish one of those packs; the land leader waits for it. |
| `leep_blob_packs` | gauge | none | Packs reads search in this process: published, minus the ones a background merge superseded. Stays near `--background-repack-packs` under load; climbing means merges do not keep up. |
| `leep_blob_pack_scans_total` | counter | `reason` = `first`, `miss_changed`, `miss_unconfirmed`, `miss_unstamped`, `miss_forced`, `tombstones`, `interval`, `repack`, `explicit` | Scans of `packs/` (listings in a bucket) by why (ADR 0070). Under load expect `miss_changed` about once per pack published (by any process) and `miss_unconfirmed` at most 10/s; `miss_forced` counts exact reads (tree nodes, a changeset's contents) that missed. `miss_unstamped` growing means a bucket without `packs/.gen`: some server is older than ADR 0070. |
| `leep_blob_miss_total` | counter | `outcome` = `found_after_scan`, `absent` | Reads and existence checks the cached pack view missed, and how they ended. Most are `absent` (new contents a create asks about); `found_after_scan` is a pack another process published. |
| `leep_blob_miss_seconds` | histogram | none | Time to resolve one such miss: microseconds when the stamps are unchanged, a directory scan or a LIST when not. |
| `leep_blob_pack_view_age_seconds` | gauge | none | Age of the pack view that answered the last miss. Small under load (packs are published often); large on a quiet store, where an unchanged stamp vouches for an old view. |
| `leep_repack_background_runs_total` | counter | `outcome` = `merged`, `error` | Background merges (ADR 0068). An error is logged and retried at the next interval. |
| `leep_repack_background_packs_merged_total` | counter | none | Packs those merges folded into a merged pack. |
| `leep_repack_background_objects_written_total` | counter | none | Objects those merges wrote. Against `leep_pack_write_objects_sum` (objects land packs wrote) it should stay below about 6. |
| `leep_repack_background_seconds` | histogram | none | Time of each merge: walk, write and publish. |
| `leep_repack_background_cleanup_seconds` | histogram | none | Time of each cleanup a fence after a merge (deleting the merged packs). |
| `leep_repack_retired_removed_total` | counter | none | Retired packs deleted by the sweep at server start and at each background interval once their fence passed (ADR 0080). Grows after restarts that left merged packs waiting; the merges' own cleanups are under `leep_repack_background_cleanup_seconds`. |
| `leep_repack_auto_runs_total` | counter | `outcome` = `ran`, `error` | Automatic delta repacks published (ADR 0100). An error is logged and retried at the next check. |
| `leep_repack_auto_skipped_total` | counter | `reason` = `threshold`, `pending`, `interval`, `busy`, `consolidation` | Checks that did not run: below every threshold, cleanups waiting on too many bytes, a consolidation that is due waits for those cleanups (ADR 0107; at most two fences), an object store's full repack ran within its interval, or another repack held the store. |
| `leep_repack_auto_seconds` | histogram | none | Time of each automatic delta repack: walk, write and publish. |
| `leep_repack_auto_input_bytes_total` / `leep_repack_auto_delta_bytes_total` | counter | none | Bytes that waited (loose files and whole packs) and pack bytes written for them. Their ratio is the compression the runs achieve. |
| `leep_repack_auto_objects_total` | counter | none | Objects the automatic runs wrote. |
| `leep_repack_auto_walks_truncated_total` / `leep_repack_consolidate_walks_truncated_total` | counter | none | Walks for delta bases cut short: by a tree they could not read or derive (a warning names the first), by the cap on derived nodes, by `walk_limit` (logged apart), or, for a consolidation, at a ref's head whose root tree is in no pack the check listed (a root in a pack published after the walk scanned the packs counts too, which errs on the careful side: the walk backs off instead of being remembered). The run goes on and packs what the walk missed whole, so compression suffers, not correctness. An occasional count can be a lazy tree node that no longer derives (evicted from the caches that derive it), and clears on its own; steady growth is the signal: damaged history (`leep-server verify`) or history past the walk limit (2,000,000 changesets). |
| `leep_repack_walk_node_bytes` | gauge | none | Encoded tree nodes of heads whose trees are not stored (ADR 0069) that a running repack walk holds, at most 86 MiB; 0 between walks, absent until the first walk ends or meets such a head. |
| `leep_repack_walk_cache_bytes` | gauge | none | Bytes in the derived-data caches the background repack walks history through, beside the server's own; dropped once no repack has walked for five minutes. |
| `leep_repack_auto_waiting_objects` / `leep_repack_auto_waiting_bytes` | gauge | none | Objects (and their bytes on disk) waiting to be compressed at the last check: loose, or in packs written whole. Falls to near zero after each run; climbing past the thresholds means runs are held or failing. |
| `leep_repack_consolidate_runs_total` | counter | `outcome` = `ran`, `error`, `held` | Consolidations of the delta packs (ADR 0107). `held`: due, but other cleanups wait on too many bytes, or another repack holds the store. An error is logged and retried at the next check. |
| `leep_repack_left_loose_objects`, `leep_repack_left_loose_bytes` | gauge | | Segment blobs (derived-data and GC mark segments) loose at the last check, left out of packing (ADR 0108). GC is what bounds them: they grow between GC runs and fall when GC deletes retired segments. |
| `leep_repack_consolidate_gain_bytes_total` | counter | none | Bytes the consolidations that ran expected to save (measured on a sample before each run). |
| `leep_repack_consolidate_seconds` | histogram | none | Time of each consolidation: walk, write and publish. |
| `leep_repack_whole_bytes_outside_largest` | gauge | none | Stored bytes of whole frames in the delta packs other than the largest, at the last check: an upper bound on what a consolidation could find there. Climbs between consolidations, falls after one. |
| `leep_blob_store_bytes` / `leep_blob_store_logical_bytes` / `leep_blob_store_size_ratio` | gauge | none | Bytes on disk of loose objects and searched packs, the bytes they decode to, and the ratio, at the last check. About 0.03–0.1 on source code once compressed; near 1 means nothing is being delta-compressed. |
| `leep_changeset_compact_steps_total` | counter | `outcome` = `ok`, `busy`, `error` | Steps of the automatic changeset compaction (ADR 0101). `busy`: another server held the compaction's lock (Postgres). An error is logged and retried at the next interval. |
| `leep_changeset_compact_corrupt_total` | counter | none | Changeset rows a pass found that do not decode; left as they are. Run `leep-server verify`. |
| `leep_changeset_compact_trained_total` / `leep_changeset_compact_rejected_total` | counter | none | Dictionaries it trained and stored, and those it trained and dropped because they would not pay for themselves (tried again once the store doubles). |
| `leep_changeset_compact_rows_total` / `leep_changeset_compact_saved_bytes_total` | counter | none | Changeset rows it rewrote, and the bytes that saved. |
| `leep_changeset_compact_seconds` | histogram | none | Time of each step that passed over the rows. |
| `leep_search_retention_passes_total` | counter | `outcome` = `ok`, `busy`, `skipped`, `error` | Passes of the search row retention (ADR 0102). `busy`: another server held its lease. `skipped`: nothing moved since a pass that deleted nothing. An error is logged and retried at the next interval; nothing is deleted after an error in the walk, and a failed restore is retried first. |
| `leep_search_retention_rows_total` | counter | `kind` = `blob-trigrams-v2`, `blob-trigrams-v1`, `tree-trigrams-v2`; `outcome` = `deleted`, `restored`, `backfilled`, `failed`, `expired` | Blob rows it deleted; deleted rows it derived again because a ref moved to a head holding the blob during the pass (a revert to old content); missing rows of current heads' blobs, and (`tree-trigrams-v2`) missing directory filters, its backfill derived; and those its backfill could not derive (a blob that cannot be read), tried again by the next pass; `expired` (`tree-trigrams-v2`): rows of directory filters no head in the window holds, deleted root first, only under `--derived-segments off` (ADR 0109). Alert on `failed` rising pass after pass. |
| `leep_search_retention_seconds` | histogram | none | Time of each pass that ran (walk, listing, deletes and rests). |
| `leep_search_retention_live_blobs` | gauge | none | Blob entries the last pass found below every head current now or within `--search-retention` (a blob under several trees counts once per tree). |
| `leep_derived_segment_passes_total` | counter | `outcome` = `ok`, `busy`, `error`, `panic` | Passes of the derived segment compactor (ADR 0104). `busy`: another server held its lease. An error is logged and retried at the next interval. `panic`: the pass panicked; passes start again after 2 minutes (twice the GC lease's lifetime), doubled for each pass that panicked since the last pass that completed, up to an hour, with an error log line each time. Any `panic` is a bug to report. |
| `leep_derived_segment_pass_seconds` | histogram | none | Time of each pass that ran. |
| `leep_derived_segments_live` / `leep_derived_segment_bytes` | gauge | `family` = `changeset-v1`, `changeset-v2`, `content-v1` | Live derived segments of each family after the last pass, and the bytes of their data blobs (ADR 0105). |
| `leep_derived_segment_unsealed_rows` | gauge | `family` | Rows of the family's kinds no live segment held when the last pass looked; seals start at 1,024 changesets (or 64 after 10 quiet minutes). |
| `leep_derived_segment_index_bytes` | gauge | `family` | Bytes the family's live segment indexes hold in memory. |
| `leep_derived_segment_merged_bytes` | gauge | `family` | Bytes the family's merged segment index holds in memory on top of the segment indexes, about 18 a key. |
| `leep_derived_segment_state_bytes` | gauge | `family` | About the bytes this server's compactor holds of the family between passes: mostly 8 for each value of a live `content-v1` segment and 33 for each keyframe its patches stand on, about 37 for each file and tree node that search retention keeps, and the rows it listed and has not sealed or retired yet. Set by each pass this server ran. |
| `leep_derived_segment_reads_total` | counter | `outcome` = `hit`; `family` | Values a read found in a segment because the row was missing. |
| `leep_derived_segment_errors_total` | counter | `what` = `manifest`, `index`, `segment`, `missing`; `family` | A manifest row that does not decode; a segment index not stored or damaged; segment data that does not decode; a data blob not stored. Each reads as missing rows, which derive again. Anything but rare: run `leep-server verify --derived`. |
| `leep_derived_segment_mismatch_total` | counter | `kind`, `family` | Rows a `retire` pass kept because they differ from their segment's value (rows win). Should stay 0: run `verify --full --derived <kind>`. |
| `leep_derived_segment_rows_retired_total` | counter | `kind`, `family` | Rows a `retire` pass deleted because a live segment holds the same value. |
| `leep_derived_segment_expiries_total` | counter | `family`; `trigger` = `dead`, `aged` | `content-v1` segments rewritten alone without their dead values (ADR 0109): `dead` when they took a third of its bytes, `aged` when they stayed over 64 KiB and 5% of it for `--derived-segments-expire-after`. |
| `leep_derived_segment_dead_bytes` | gauge | `family` | About the bytes of `content-v1` data blobs dead values took at the last pass that knew what is live: what expiries will reclaim. |
| `leep_derived_segment_filters_expired_total` | counter | `family`; `place` = `row`, `segment` | Directory filters no head in the search retention window holds, removed root first by a `content-v1` pass (ADR 0109): rows deleted (mode `retire`, past the family's store feature), and values left out of segments by one manifest swap (only segments whose dead filters take 64 KiB and 5% of them, at most 16 MiB of segments a round). A round runs at most once per `--derived-segments-expire-after`. |
| `leep_derived_segment_filter_rounds_aborted_total` | counter | `family`; `reason` = `stale_walk`, `ref_moved`, `slow` | Directory filter expiry rounds that did not reach their swap (ADR 0109). `stale_walk`: a pass found the round due but its live set walked before the last ref move, and left it to a pass with a current walk (one count per such pass). `ref_moved`: a ref moved during the round; tried again in 15 to 60 minutes when it had stored nothing, else in 1 to 4 hours (its blobs are orphans for `gc`). `slow`: over an hour from its first store to its swap; each such round in a row doubles the next wait, up to `--derived-segments-expire-after`, and from the third a warning is logged (the round's segments take longer than the hour to store: a slow object store). Steadily rising counts with `leep_derived_segment_filters_expired_total{place="segment"}` flat mean lands come faster than a round completes. |
| `leep_derived_segment_filter_late_ref_moves_total` | counter | `family` | Filter expiry rounds that found a ref had moved after they had removed filters (rows or segment values), at whichever check found it (ADR 0109): a head that appeared meanwhile may lack filters until search retention's backfill derives them again (its next pass on this server; on another, within a day). On a busy store it rises with `ref_moved` aborts; each one costs a derivation, never a wrong answer. |
| `leep_derived_segment_age_clock_resets_total` | counter | `family` | Passes that started the `content-v1` age and keyframe clocks again because this server's previous pass of the family ended more than about two pass intervals before (another server held the lease, or no pass ran): expiries by age come later. |
| `leep_changeset_dictionary` | gauge | none | The id of the newest changeset dictionary (0: none yet). |
| `leep_land_cancelled_total` | counter | none | Lands whose caller went away (timeout, disconnect) while queued, dropped before their batch replayed them. |
| `leep_land_batch_deadline_total` | counter | none | Lands whose batch was still retrying 60 s after its first attempt (`MAX_BATCH_LIFETIME`, ADR 0059) and gave up instead of moving the ref. They are answered 409, or 500 if an earlier ref move of the batch failed and may have applied. Clients resend; keyed lands are then answered from their record. Anything but rare means a store so slow, or a ref so contended, that lands do not finish. |
| `leep_land_answered_from_record_total` | counter | `original` = `present`, `missing` | Keyed lands answered from their land id record instead of landing again (ADR 0057). `missing`: the changeset was no longer stored (garbage collected, ADR 0059) and the record answered without reading it. |
| `leep_gc_changeset_doom_conflicts_total` | counter | none | Writers answered 409 because a changeset they named stayed *deleting* for 30 s: a changeset collect was killed between announcing a delete and settling it (ADR 0059). The next collect settles it. |
| `leep_gc_fence_active` | gauge | none | 1 while a changeset condemnation round is open (`gc-fence-active-v1`), as this server last read it; writers then read fence rows for what they name. 0 when no sweep has condemned anything unresolved. |
| `leep_gc_changesets_rescued_total` | counter | `by` = `create`, `land`, `ref`, `attest`, `mirror` | Condemned changesets a writer rescued because it was about to store something naming them (ADR 0059): a child, a land, a ref move, a signature or review, a git mirror map. 0 until a changeset sweep condemns; a steady rate means agents build on changesets the sweep found unreachable. |
| `leep_review_requests_created_total` | counter | none | Review requests opened (`POST /v1/review-requests` that did not answer an existing one; ADR 0086). |
| `leep_review_requests_closed_total` | counter | `state` = `landed`, `withdrawn`, `superseded`, `expired` | Review requests closed: by the follow-up of a land or by a listing that found the changeset on its ref (`landed`), by their requester (`withdrawn`), by the requester asking again about newer work (`superseded`), or by a listing or read past `--review-request-expiry` (`expired`, default 3 days; ADR 0110). |
| `leep_review_request_close_errors_total` | counter | none | Land follow-ups that failed or timed out while closing review requests. The land itself had succeeded; the requests close at the next listing when their changeset is on the ref's first-parent chain, else stay open until withdrawn. A steady rate means the metadata store is failing these small writes. |
| `leep_review_request_squash_errors_total` | counter | none | Squashes a land added whose `squash-of-v1` row or history could not be read while closing review requests (ADR 0087, amended 2026-12-26), most often a tip swept after its branch was deleted. That squash's branch requests stay open; the land and the other requests are not affected. |
| `leep_sessions_active` | gauge | none | Sessions stored as active (ADR 0095), counted at most 100,000, refreshed every minute by each server. Idle ones (not heard from for 10 minutes) are included until the sweep expires them after 24 hours. |
| `leep_sessions_started_total` | counter | `origin` = `declared`, `inferred` | Sessions created or revived: by `POST /v1/sessions`, or from a changeset carrying `agent.session`. |
| `leep_sessions_ended_total` | counter | `state` = `landed`, `expired` | Sessions ended by a land of their head, or by the expiry sweep. |
| `leep_sessions_refused_total` | counter | none | Sessions not inferred because their principal already had 1000 active (`MAX_ACTIVE_PER_PRINCIPAL`). |
| `leep_session_beats_dropped_total` | counter | `reason` = `full`, `principal` | Heartbeats of new keys not held because this server already holds 100,000 sessions' beats (`full`) or 2,000 of that principal's (`principal`, a token sending made-up keys); those sessions only look idle sooner. |
| `leep_session_hook_errors_total` | counter | `hook` = `created`, `landed`, `beats`, `sweep`, `notes_sweep`, `events_sweep`, `events_tail`; `reason` = `error`, `timeout`, `busy` | Session updates that failed, timed out or were skipped. The answer they followed was not affected (ADR 0095); a steady rate means the coordination writes are failing and `leep who` is going stale. |
| `leep_overlap_notices_total` | counter | `level` = `near`, `in_scope`, `same_file`, `claimed`, `possible_duplicate`, `landed` | Notices put in answers (ADR 0096), each counted once when said. |
| `leep_duplicate_sessions_flagged_total` | counter | `by` = `task_key`, `similar`, `words` | `possible_duplicate` notices said: the same task key, a declared title and approach at least 60% alike, or sharing most of their telling words unless each names its own part of the tree (ADR 0096). |
| `leep_notices_followed_total` | counter | `level` | Notices followed within 10 minutes: the session's declared scope and claims stopped covering the path the notice was about, or the session ended. Against `leep_overlap_notices_total` it is the share of notices agents act on; a level that is almost never followed is noise (design F.3). |
| `leep_notices_omitted_total` | counter | `reason` = `timeout`, `error`, `full` | Parts of notices left out of an answer: the path, `landed` or duplicate part took over 150 ms (`timeout`; 2 s for an overlaps query) or failed (`error`), or the server's memory of said notices was full (`full`, 100,000 sessions, purged of expired entries at most once a minute). The other parts still came, and the answers themselves were unaffected; a steady `timeout` rate means the coordination store, or the history reads of `landed`, are slow. |
| `leep_review_overlaps_omitted_total` | counter | `reason` = `timeout`, `error`, `busy`, `shutdown`, `queue_full` | Review overlap work left undone (ADR 0140): a land's `review_ref` notices took over 50 ms (`timeout`) or a ref's paths could not be read (`error`, once per head; that ref is left out for five minutes, then tried again), the background stopped because foreground reads held every `log_filtered` permit (`busy`) or the server was stopping (`shutdown`), or over 1,024 refs waited (`queue_full`). Answers are unaffected; a steady `timeout` rate means the landed refs' diffs are slow. |
| `leep_review_overlaps_misses_total` | counter | none | Review refs a land or `GET /v1/refs/{name}/overlaps` could not compare because their paths were not held, and queued. High after a restart; steadily high means `--review-overlap-cache-bytes` is too small for the open refs. |
| `leep_review_overlaps_computed_total` | counter | none | Review refs' changed paths worked out (one merge base and one diff each). |
| `leep_review_overlaps_cache_bytes` | gauge | none | Bytes the review overlap cache holds, at most `--review-overlap-cache-bytes`. |
| `leep_review_overlaps_cache_entries` | gauge | none | Review refs the overlap cache holds. |
| `leep_notes_added_total` | counter | `trust` = `agent`, `human`; `kind` = `finding`, `gotcha`, `decision`, `howto` | Notes written (`POST /v1/notes`, ADR 0098). `trust` is the writing token's `kind`. |
| `leep_notes_refused_total` | counter | `reason` = `too_many`, `rate`, `daily`, `invalid`, `supersede`, `lock`, `report_rate`, `endorse_forbidden`, `endorse_conflict`, `endorse_other` | Notes and reports refused (`report_rate`: a principal that hid 30 notes by reports in the last hour, 429): the principal had 200 open (`too_many`, 400) or wrote 30 in the last hour (`rate`, 429) or 100 in the last day (`daily`, 429), the text, anchor or kind was bad (`invalid`; also a path not at the revision), or the note it superseded was another's or no longer open (`supersede`). `lock` counts a note write (`POST /v1/notes`, a supersession included), a report or an endorsement refused with 503 `note-lock` after waiting 2 s: for a write, on another write of the same principal or on the note's row; for a report or an endorsement, on the note's row (safe to retry; a steady rate means writes are stuck behind one another). A steady `rate` or `too_many` from one token is a runaway or hostile writer: look at its notes (`leep note list --principal NAME`). |
| `leep_notes_reported_total` | counter | `effect` = `hidden`, `counted` | Notes reported: an open agent note nobody endorsed is hidden at once (`hidden`), as is a human or endorsed one reported by a human owner of its path; any other report of those, or of one already closed, is only counted. Many `hidden` reports of one principal's notes are a reason to revoke them (`leep-server notes revoke`). The reporter is not a label (unbounded); each report is an INFO log line `note reported` with `note`, `reporter` and `effect`, and a hidden note records `reported_by`. |
| `leep_notes_endorsed_total` | counter | none | Notes a human owner endorsed (`POST /v1/notes/{id}/endorse`, ADR 0098). Refusals count in `leep_notes_refused_total` as `endorse_forbidden` (not a person's token, not an owner, the writer), `endorse_conflict` (closed or stale), `lock` (503 `note-lock`) or `endorse_other`. |
| `leep_notes_stale_suppressed_total` | counter | none | Stale agent notes left out of context packs: their file changed since they were written. Steadily high means agents leave notes on fast-moving files; they are still listed by `GET /v1/notes` with `stale: true`. |
| `leep_context_notes_total` | counter | `trust` = `endorsed`, `human`, `agent` | Notes context packs carried, after the budget cut. Against `leep_context_packs_total`, notes per pack; `endorsed` near zero means owners are not endorsing. |
| `leep_notes_swept_total` | counter | `reason` = `expired`, `closed` | Notes deleted by the per-minute sweep: open ones past their life (90 days for agents, 365 for humans), and superseded, retracted or reported ones 30 days after they closed. |
| `leep_events_appended_total` | counter | `kind` = `session.started`, `session.paths`, `session.ended`, `note.added`, `note.endorsed`, `note.superseded` | Coordination events appended (ADR 0099), by the server that emitted them, every 250 ms. |
| `leep_events_dropped_total` | counter | `reason` = `full`, `error`, `off` | Events lost before they were stored: the server's buffer of 10,000 was full (`full`), the append failed (`error`, logged as `appending events failed`; also an append refused after waiting 2 s for the events lock, logged with `another events append is in progress`, which means an append is stuck rather than the store failing), or the store keeps no events (`off`). No answer was affected; readers miss those events and resync from state. A steady `error` rate means the coordination store is failing. |
| `leep_event_waiters` | gauge | – | Long-polls and streams of `GET /v1/events` waiting on this server. At most 10,000 (64 per principal). |
| `leep_events_refused_total` | counter | `reason` = `server`, `principal`, `lagged` | Waiting event reads refused with 503 `Leep-Refused: events` because the server (`server`) or the principal (`principal`) had as many waiting as it allows, and streams reset because their reader fell 64 events behind (`lagged`). |
| `leep_events_oldest_age_seconds` | gauge | – | Age of the oldest event kept, set by each sweep. Above `--events-retention` plus a few minutes, the sweep is falling behind the appends (it deletes for up to 5 s a minute per server). |
| `leep_events_cursor_expired_total` | counter | – | Event reads answered 410 `cursor_expired`: the reader was more than `--events-retention` behind, or its cursor came from another store (a restore). Each costs that reader a resync. |
| `leep_context_packs_total` | counter | none | Context packs answered (`POST /v1/context`, ADR 0097). Against `leep_sessions_started_total{origin="declared"}`, roughly packs per session. |
| `leep_context_bytes_total` | counter | none | Bytes of items those packs returned (the envelope aside). Divided by `leep_context_packs_total`, the average pack. |
| `leep_context_items_cut_total` | counter | `section` = `files`, `owners`, `history`, `in_flight`, `ref_health`, `duplicates`, `notes`, `suspects` | Items left out to keep packs within their budget. A section cut on most packs at the default budget is a sign its quota is too small. |
| `leep_context_sections_omitted_total` | counter | `section` = `search`, `co_change`, `owners`, `history`, `in_flight`, `ref_health`, `duplicates`, `notes`; `reason` = `timeout`, `error`, `off`, `bound` | Parts of packs left out: over their 1 s bound (or the 2 s of the call), failed, or `off` without sessions; for `notes`, `bound` (notes past the 32 checked, or the 256-row probe cap) and `timeout` may also mark a section that came in part. The rest of the pack still came. A steady `timeout` on `search` or `co_change` means the indexes lag or the search class is busy; on `in_flight` or `duplicates`, a slow coordination store. |
| `leep_land_leases_held` | gauge | none | Refs whose land lease this server holds ([Several servers on one ref](#several-servers-on-one-ref), ADR 0056). |
| `leep_land_lease_acquired_total` | counter | none | Land leases this server took. Under steady traffic about one per hot ref per server restart; more means leases change hands. |
| `leep_land_lease_lost_total` | counter | `reason` = `taken`, `idle` | Leases this server stopped holding: another server took it after this one failed to renew it for the TTL (`taken`), or it released it after 30 s without a land (`idle`). |
| `leep_land_forwarded_total` | counter | `outcome` = `answered`, `not_leader`, `failed`, `lease_changed`; with `failed`, `reason` = `not_allowed`, `connect`, `timeout`, `reset`, `redirect` | Lands this server sent to the lease holder. `failed` (no answer) is retried to the same holder or its successor, never batched here while the lease is live; `not_allowed` means the lease names an address outside the allow-list. |
| `leep_land_lease_read_failed_total` | counter | none | Reads of a lease that failed; the land went on with the last lease read while that was still live. |
| `leep_land_forward_gave_up_total` | counter | none | Lands answered 409 after 30 s without reaching the server coordinating their ref. |
| `leep_land_received_forwarded_total` | counter | none | Lands forwarded here by an allowed peer. |
| `leep_land_rerouted_total` | counter | none | Lands handed back because this server lost the lease before replaying them; each is routed again. |
| `leep_land_routed_total` | counter | `route` = `uncoordinated` | Lands batched here with coordination on but no lease: no live lease was known and none could be taken (the store failing). They race the CAS as without coordination. |
| `leep_derive_total` | counter | `kind` | Derived values computed (cache hits in the meta store are not counted). |
| `leep_derive_duration_seconds` | histogram | `kind` | Time to compute one derived value. |
| `leep_generation_input_mismatches_total` | counter | none | Refusals of a parent `generation` row that did not equal one more than its own parents', where a create or a derived range read it: a retry of the same create counts again, so it counts refusals, not distinct rows. Any rise is damage or a bug: run `leep-server verify`, then `leep-server repair rederive --kind generation`. |
| `leep_tree_noop_modifies_total` | counter | none | `Modify` changes that set a file to exactly the entry its parent's tree already held, counted once, where a client's changeset is created or its root first derived; gc, merges, rebased copies and land retries do not count. Clients may send them, so they are not refused. A rise with no client change may mean a parent's `root_tree` row names a later tree than it should: run `leep-server verify`. |
| `leep_warm_refs_total` | counter | `result` = `ok`, `error` | Ref heads the background warmer derived indexes for (ADR 0028). Each index group warms in a loop of its own, so a head counts once per group (three times with `--warm-search`). Each loop tails the ref log every pass and lists every ref every 5 s on its own, so the warmer makes up to three times those cheap reads. Errors are retried by the next full listing of refs, every 5 s. |
| `leep_warm_duration_seconds` | histogram | `group` = `history`, `log-filter`, `search`, `blame` | Time for one index group's loop to warm the heads that moved since its last pass, together (ADR 0058). Seconds to hours after an import or a restart onto a large history; milliseconds once warm. `blame` is the blame warmer's passes that looked at a changeset (ADR 0083), at most about 200 ms each. |
| `leep_warm_blame_total` | counter | `result` = `written`, `missed`, `skipped` | Tracked files a landed changeset wrote, by what the blame warmer did (ADR 0083): `written` extended the file's cached blame by one diff; `missed` found no cached blame at the parent's newest changer (a merge, rename, gap or restart broke the chain), so the file is cold on that ref until blamed again; `skipped` was a creation, rename, merge, a version over 1 MiB or not UTF-8. A high `missed` share means blames are spread over files changed between blames. |
| `leep_warm_blame_shed_total` | counter | | Blame warmer passes skipped because every `blame` read permit was taken (ADR 0083, ADR 0074). The lands wait for a later pass. Steadily rising with `leep_read_class_shed_total{class="blame"}`: the class is too small for the blame load. |
| `leep_blame_memory_budget_bytes` | gauge | | The blame memory budget, `--blame-memory` (ADR 0065); absent when it is `0`. |
| `leep_blame_memory_reserved_bytes` | gauge | | What the large blame replays running now reserved from the budget. Near the budget with `leep_blame_memory_waits_total` rising: large blames are queueing. |
| `leep_blame_memory_waits_total` | counter | | Detached blames that waited for room in the budget. |
| `leep_blame_tracked_paths` | gauge | | Files whose blames the blame warmer keeps current: those blamed in the last 30 minutes, at most `--warm-blame-paths`. |
| `leep_line_log_pages_total` | counter | none | Pages of `GET /v1/log/{id}/lines` answered (ADR 0144). Each page builds the file's version graph as a cold blame does, then diffs the versions it steps through. |
| `leep_line_log_versions_total` | counter | none | Versions a line log stepped through (one diff against each parent's version). Against `leep_line_log_pages_total`, the work per page. |
| `leep_line_log_bytes_read_total` | counter | none | File bytes line logs read: at most 64 MiB a page, or 96 MiB when a page's first version, its four parents and the asked one are each 16 MiB (ADR 0144). |
| `leep_line_log_page_ends_total` | counter | `end` = `done`, `entries`, `bytes`, `time`, `answer` | Why each page ended: the walk finished, or it reached `limit` entries, 64 MiB read, 5 s, or 4 MiB of range text as sent, and answered `next`. A rising `time` share means line logs of large files are slow; clients page on, each page still making progress. |
| `leep_line_log_stops_total` | counter | `reason` = `not_text`, `too_large`, `walk_limit`, `too_many_lines`, `too_many_parents` | Lines of history a line log ended early, as its `stops` say: a version not UTF-8 or over 16 MiB or 1,000,000 lines, blame's bound of 1,024 followed walks, over 64 versions (16 ranges in one) open at once, or a merge's parents past its fourth. |
| `leep_warm_delay_seconds` | histogram | `group` = `history`, `log-filter`, `search` | Time from a ref move until the warmer stored that head's indexes of one group, at **1-second resolution**: the ref log records whole seconds, so every sample is an integer and 0 means the same second. Recorded only for moves the ref-log tail found, not for refs a full listing turned up. How far the indexes trail the refs; 0 or 1 when the warmer keeps up, so read it as a count of slow warms rather than a latency below a second. |
| `leep_index_lease_held` | gauge | `kind` | 1 while this server holds the index lease of the group named by its primary kind (`history-tree-v4`, `log-filter-v1`, `tree-trigrams-v2`), `--indexing lease` only (ADR 0058). |
| `leep_index_lease_acquired_total` | counter | `kind` | Index leases this server took (a new epoch). |
| `leep_index_lease_lost_total` | counter | `kind`; `reason` = `taken`, `store` | Index leases lost: another server took it after renewals stopped (`taken`), or renewals failed until the view ran out (`store`). |
| `leep_index_derived_total` | counter | `kind` | Changesets (heads, for search) the lease holder's passes indexed. |
| `leep_index_rows_total` | counter | `kind` = `history-tree-v4`, `log-filter-v1`, `blob-trigrams-v2`, `tree-trigrams-v2` | Rows the background warmer derived, in any indexing mode, by the kind of row: a changeset's row for history and log filters, and both search kinds for a search warm. `leep_derive_total{kind}` less this is what queries derived inline. A warm that waited for a search deriving the same tree counts nothing. |
| `leep_index_backlog_changesets` | gauge | `kind`, `lane` = `tip` | Changesets the holder's last pass found missing. |
| `leep_index_lag_seconds` | gauge | `kind` | Age, by the ref log's whole seconds, of the oldest ref move a pass started on and had not indexed; 0 once a pass completes. |
| `leep_query_unindexed_scanned_total` | counter | `route` = `log`, `log_filter`, `last_change`, `blame`, `search` | Changesets (files, for search) a bounded query examined without index rows. |
| `leep_query_indexing_answers_total` | counter | `route`; `mode` = `retry`, `legacy` | Queries answered 503 because their index was over budget behind (`legacy`: requests without `Leep-Indexing`, after their wait and larger scan). Subtracted by `LeepServerErrors`. |
| `leep_query_stale_answers_total` | counter | `route` | `stale-ok` queries answered at an older changeset. |
| `leep_query_scans_skipped_total` | counter | `kind` = `history-tree-v4`, `log-filter-v1` | Bounded walks not made because the skiplists showed the un-indexed first-parent chain alone was over the budget (ADR 0073). Rising with `leep_index_backlog_changesets` means the index is behind and queries are answering without walking the gap. |
| `leep_query_inline_derive_total` | counter | `route` | Queries in `lease` or `off` mode that found no live index lease and derived inline. Stays 0 while an indexer runs. |
| `leep_query_index_wait_seconds` | histogram | none | Time requests without the header waited for the indexer. |
| `leep_query_index_waiters` | gauge | none | Requests waiting for the indexer now (at most `--index-waiters`). |
| `leep_query_index_wait_refused_total` | counter | none | Requests that found every waiter's place taken and did not wait. |
| `leep_query_rows_vanished_total` | counter | `kind` | Bounded queries that met index rows deleted under them (a `repair drop` racing them) and answered 503. |
| `leep_create_last_merge_skipped_total` | counter | none | Changesets stored without their `last_merge-v1` row because the parent's was missing; `upgrade-index` backfills them. |
| `leep_land_damaged_origin_rows_total` | counter | none | `rebased-origin-v1` rows that did not decode and that a land, the closing of review requests or a context pack went past, each counted once per server; repair them with `leep-server repair rebased-origin`. |
| `leep_derived_damaged_rows_total` | counter | `kind` | Ancestry and root tree rows that did not decode and that a read computed from the parents instead, each counted once per process, for the first 100,000 distinct rows a process meets (it stops counting after that); `kind` is `skiplist`, `generation` or `root_tree`. `leep-server verify --full` reports them and `leep-server repair rederive --kind KIND` rewrites them. |
| `leep_squash_held_appends_total` | counter | none | `squash-held-v1` rows a squash's write or the backfill added a squash to (ADR 0129): one compare-and-swap each, sent 256 to a call. |
| `leep_squash_held_append_retries_total` | counter | none | Those swaps lost to another writer of the same row; each such row is read again and swapped in the next round. Steady growth means many squashes of one review ref at once. |
| `leep_squash_held_undecodable_total` | counter | none | `squash-held-v1` rows that did not decode and were replaced, losing their other entries; run `leep-server index-squash-holds`. Should stay 0. |
| `leep_search_total` | counter | `indexed` = `true`, `false` | Searches served; `false` means the query had no required trigram and scanned files directly. |
| `leep_search_duration_seconds` | histogram | none | Whole search call, including any index rows it derived. |
| `leep_blob_cache_hits_total` | counter | none | Blob reads served from the in-memory cache. |
| `leep_meta_pool_connections` | gauge | `pool` = `data`, `land`, `index`; `state` = `in_use`, `idle` | Open Postgres metadata connections per pool, as of that pool's last call (ADR 0067, 0073). `data` at `in_use` = `--meta-pool-size` with lands slow means request handlers are queueing for connections; each that waited over 2 s is logged at debug level only (`RUST_LOG=info,sqlx::pool::acquire=debug` brings the lines back), while a slow wait on the other pools is a warning. `land` is the reserve of `--meta-land-pool-size`, `index` the warmer's reserve of `--meta-index-pool-size`. |
| `leep_meta_statements_total` | counter | `op` = the `MetaStore` method (`get_ref`, `get_derived_many`, `cas_ref_logged_chain`, ...; the changeset reads of history walks' read-ahead and of range derivation count under `get_changesets_within`) or an internal read (`load_dicts`, `walk_step`, ...); `pool` = `data`, `land`, `index` | Queries and transactions the Postgres and SQLite metadata stores sent, one per call (a transaction counts once; lease calls are not counted). Divided by lands, it is the work per land independent of the hardware: the CI ratio bench fails when it grows by more than 15% (30% on the land pool; ADR 0081). A rate that rises while lands per second stay flat means some path makes more calls per request. SQLite reports every call under `data`. |
| `leep_meta_sqlite_joined_writes` | histogram | none | Plain writes that one SQLite commit held (ADR 0151). They join while an earlier write runs, so a mean well above 1 means writers wait for the disk. SQLite only. |
| `leep_blob_cache_misses_total` | counter | none | Blob reads that went to the durable store. |
| `leep_blob_cache_bytes` | gauge | none | Bytes held in the cache, each blob with about 300 bytes of the cache's own bookkeeping. |
| `leep_blob_cache_entries` | gauge | none | Blobs held in the cache. |
| `leep_batch_frame_cache_hits_total` | counter | none | Blobs of `POST /v1/blobs/batch` answers whose zstd frame (or that they stay raw) the frame cache knew (ADR 0148): no compression, no permit. |
| `leep_batch_frame_cache_misses_total` | counter | none | Blobs it did not know, compressed if a permit was free. Misses that stay high while the same tree is cloned again mean `--batch-frame-cache-bytes` is smaller than the trees cloned within 5 minutes of each other pack to. |
| `leep_batch_frame_cache_bytes` | gauge | none | Bytes the frame cache holds, at most `--batch-frame-cache-bytes`: its frames as malloc allocates them, its map's whole table (removals do not shrink it) and its order's nodes, up to 9% off malloc's count as measured with glibc on Linux. |
| `leep_batch_frame_cache_entries` | gauge | none | Blobs it holds a frame, or a stays-raw mark, for. |
| `leep_batch_frame_cache_rebuilds_total` | counter | none | Times the frame cache moved its entries into a new table of the same size, to clear the slots that pushing entries out leaves deleted, instead of doubling a table whose doubled size does not fit within `--batch-frame-cache-bytes` beside what the cache holds. Each rebuild first frees a sixteenth of the table, so they come at most once per that many new entries: at the default limit, once per 28,672 with entries of blobs that stay raw alone, and about once per 460,000 with frames of 200 bytes to 3 KiB. |
| `leep_batch_frame_cache_rebuild_seconds` | histogram | none | How long each rebuild held the frame cache's lock, during which batch answers wait for it: at the default limit about 84 ms with entries of blobs that stay raw alone (458,752 entries of room), and about 11 ms with frames of 200 bytes to 3 KiB (114,688). |
| `leep_derive_cache_bytes` | gauge | `cache` | Bytes each in-memory cache of derived data holds (`--derive-cache-bytes`): each entry is charged what it keeps on the heap, its map slot and `Arc` included, within about 20% of malloc's own count (glibc on Linux, where it was measured). Set every 10 s. `ancestry` counts its two maps' tables, their room included, and its entries' parents. `new-skiplists` and `unstored-tree-origins` are bounded by entries and estimated at a measured size per entry. |
| `leep_derive_cache_entries` | gauge | `cache` | Entries each of those caches holds. |
| `leep_derive_cache_limit_bytes` | gauge | `cache` | What each may hold. The byte-bounded ones add up to `--derive-cache-bytes`; `ancestry`, `new-skiplists` and `unstored-tree-origins` come on top. A cache at its limit is full, not leaking. |
| `leep_pack_cache_bytes` | gauge | none | Bytes of decoded objects the packed blob store keeps (64 MiB at most per store, bookkeeping included as for the blob cache), apart from `--cache-bytes`. |
| `leep_blob_pack_index_bytes` | gauge | none | Bytes the packed blob store's loaded pack indexes hold, with each pack's id and tombstones, as malloc allocates them. Set whenever the packs it reads change. No limit: it grows with the packed objects, about 40 to 50 bytes each. |
| `leep_notices_remembered_bytes` | gauge | none | Bytes of what the server remembers about notices (ADR 0096): which notices each session was told, and the `landed` walks kept per session. Set when that memory is purged of what expired, and of sessions this server ended (a land or an abandon) 5 minutes or more before that did not come back: every 5 minutes while notices are asked for, every minute while it is full. Bounded by 100,000 sessions told and 10,000 walks kept; a walk not asked for in 30 minutes goes at the next purge. |
| `leep_malloc_bytes` | gauge | `state` = `used`, `free` | Linux with glibc: what malloc has handed out (`used`) and what it holds freed (`free`, including pages already given back). Resident memory well above `used` is freed memory malloc keeps; see [Malloc arenas](#malloc-arenas). |
| `leep_malloc_trims_total` | counter | none | Times freed memory was given back to the kernel (`--malloc-trim-bytes`). |
| `leep_malloc_trim_seconds` | histogram | none | Time one of those took. Allocation waits while it runs. |
| `leep_malloc_info_seconds` | histogram | none | Linux with glibc: time one `mallinfo2` took, the reading of malloc's figures every 10 s (and once per stall). It walks every arena under its lock, so allocation waits while it runs, as for a trim. |
| `leep_tick_lateness_seconds` | histogram | `clock` = `runtime`, `thread` | How late a tick due every 100 ms came: `runtime` on a task of the async runtime, `thread` on a plain thread of the process that allocates nothing and takes no lock. Normally under a millisecond. See [Stalls](#stalls). |
| `leep_worker_holds_total` | counter | none | Times a worker of the async runtime was held for 1 s or more: it did not park and its busy time did not move, so one task kept it. Each is also one WARN line once it ends. See [Stalls](#stalls). |
| `leep_worker_held_seconds` | gauge | none | The longest hold of a worker in progress, 0 when none. Set by the runtime every 100 ms, so it shows only while some worker still runs the runtime's clock. |
| `leep_stalls_total` | counter | `late` = `runtime`, `process`, `thread` | Stalls of 1 s or more, each also one WARN line: only the runtime late (`runtime`), both (`process`), or only the thread (`thread`). All three series exist from startup. |
| `leep_requests_limited_total` | counter | `reason` = `rate`, `concurrency`, `size`; `token` | Requests refused by a request limit (ADR 0020). `token` is the token's name, `signed` for every signed token, `agents` for the budget the agents below one root share, `login` for GitHub logins, or `anonymous` for every client address when there is no tokens file. |
| `leep_requests_in_flight` | gauge | `token` | Requests in progress, until their response body has been sent. Only tokens that have a limit are tracked. |
| `leep_request_body_bytes_in_flight` | gauge | none | Body bytes the requests in flight hold of the `--max-inflight-bytes` budget: each request's `Content-Length`, or its route's cap when it declares none, from admission until its handler finishes. |
| `leep_request_body_budget_bytes` | gauge | none | The `--max-inflight-bytes` budget, for ratios. |
| `leep_request_body_refused_total` | counter | `reason` = `budget`, `principal`, `size`; `class` = `blob`, `blob-batch`, `json`, `submit` | Requests refused by the server-wide body limits: `budget` is a 503 because the budget was spent, `principal` a 429 because the token already holds its share of it, `size` a 413 over `--max-blob-bytes` (`class="blob"`), over the smaller of 8 MiB and `--max-blob-bytes` for a batch of blobs (`class="blob-batch"`, `POST /v1/blobs/upload`, ADR 0134), over `--max-json-body-bytes` (`class="json"`), or over the smallest of 1 MiB and both for a small change sent whole (`class="submit"`, `POST /v1/submit`, ADR 0150). All twelve series exist from startup. |
| `leep_read_class_permits` | gauge | `class` = `search`, `land_check`, `blame`, `log_filtered` | Permits of an expensive read class (`--read-concurrency`, ADR 0060): how many such requests this server runs at once. Absent for a class that is `off`. |
| `leep_read_class_in_flight` | gauge | `class` | Requests of the class holding a permit, until their response body has been sent or dropped. A search that waits for the indexer holds none meanwhile. |
| `leep_read_class_shed_total` | counter | `class` | Requests of the class refused at once with `503` `unavailable`, `Retry-After` and `Leep-Refused: read-class` because every permit was in use; for `blame`, also blames and line-log pages the memory budget refused (ADR 0065); for `search`, also searches that waited for the indexer and found no permit after it. They also count in `leep_http_requests_total` as 503; `LeepServerErrors` subtracts them. The series exist from startup for each limited class. |
| `leep_read_class_admitted_total` | counter | `class` | Requests of the class that got a permit. With `leep_read_class_shed_total`, the share shed. A search refused after its wait for the indexer counts in both: it was admitted before the wait. |
| `leep_read_class_completed_total` | counter | `class` | Admitted requests answered 2xx, counted when the permit is released. Per permit, the class's throughput (`LeepReadsShedding`). |
| `leep_land_admission_refused_total` | counter | `route` = `direct`, `forwarded` | Lands refused at once with `503` `unavailable`, `Retry-After` and `Leep-Refused: admission` because their ref's queue was at `--land-queue-batches` ([Land admission](#land-admission), ADR 0060). `forwarded`: the land came from another server, which relays the 503. Counted by the server that batches the ref; both series exist from startup. Not in `leep_land_total`. They also count in `leep_http_requests_total` as 503, a forwarded one on both servers; `LeepServerErrors` and `LeepLandErrors` subtract them. |
| `leep_land_queue_batches` | gauge | none | The largest land queue, in batches, over the refs this server batches: the waiting lands over 64, rounded up, plus one while a batch is in flight (or two pipelined ones, one committing and the next replaying onto it, ADR 0072). A land waits about one batch time per batch. No ref label: the hottest queue is what matters. |
| `leep_land_replays_total` | counter | `path` = `fast`, `slow` | Lands replayed onto a moved head (not fast-forwards or lands answered without a move): `fast` copied the stack without a merge because nothing the ref changed since its base touches its paths, `slow` replayed it with a three-way merge per changeset (ADR 0066). Both series exist from startup. |
| `leep_create_lazy_trees_total` | counter | | Creates that stored no tree node (ADR 0069, `--lazy-create-trees on`). |
| `leep_lazy_tree_derivations_total` | counter | | Trees of creates rebuilt in memory because a read needed a node that was not stored (ADR 0069). A rate near the read rate of unlanded changesets is normal; one that tracks every log or blame means a history made of lazy creates is walked cold. |
| `leep_lazy_tree_derive_seconds` | histogram | | Time of one such rebuild, the whole chain down to a stored tree. |
| `leep_lazy_tree_materialized_total` | counter | | Unstored trees a land stored because it moved a ref to the changeset as it is (a fast-forward or a first land). |
| `leep_search_pred_unreadable_total` | counter | | Search filter derivations whose predecessor's tree (the first parent's, which rows are patched on) could not be derived, so the rows were derived whole (ADR 0069 section 5). The answer is right, the rows larger. A warning names the predecessor's changeset (once per tree, until the remembered set of 4096 is cleared). Other read errors, such as a corrupt node, still fail the derivation. Causes and actions: (1) a node lost from a stored tree on the line: `leep-server verify` reports `missing_tree`, and `leep-server repair rederive --kind root_tree` restores it; (2) no stored tree within 64 first parents: a lazy create stores a tree at least every 8, so this means stored roots were lost (as in 1) or the line was written under a longer bound, and no tool stores such a line's trees yet; (3) a parent's row in a derived segment this process has not loaded yet, which clears by itself within the segment view's refresh, so a rate that stops needs nothing; (4) a read under changesets that do not lead to the tree, which `verify` cannot see: a bug in Leep, worth reporting with the logged changeset. |
| `leep_land_replay_seconds` | histogram | `path` | Time one land's replay took, by path. |
| `leep_land_fast_map_total` | counter | `result` = `hit`, `overlap`, `cold`, `window`, `ineligible` | What the leader's write map said about a replayed land: `hit` took the fast path; `overlap` touches a path the ref changed since its base; `cold` is based on a head older than what the map has seen since this server started leading the ref (or since another server moved it, or the ref went 10 minutes without a land and the map was dropped); `window` is based further back than what the map holds (32,768 changesets, or 2^20 paths and directories); `ineligible` has no base on the ref's first-parent line (a stack on its own landed copy, a root). All but `hit` replay the slow way. |
| `leep_land_fast_map_resets_total` | counter | none | Times a write map started again from the current head: another server moved the ref, a swap was lost, or a fast-forward was too long to follow. A map that is full forgets its oldest changesets instead, and lands based on those count as `window`. |
| `leep_land_batch_replay_seconds` | histogram | none | Time one batch attempt spent replaying its lands, before storing them and moving the ref. |
| `leep_land_batch_tree_seconds` | histogram | none | The part of that time spent building the copies' trees. |
| `leep_land_admitted_priority_total` | counter | none | Lands sent with a `human` token that were admitted past the queue bound, into the headroom kept for people ([Land admission](#land-admission)). Counted by the server that batches the ref. Not in `leep_land_admission_refused_total`. |
| `leep_land_batch_seconds` | histogram | none | Time each batch added to its ref's queue: from its start, or the previous batch's end if later, to its end. Under `--land-queue-seconds` (ADR 0068) the queue's moving average of it sets how many lands are admitted, so rising batch times show up in `leep_land_admission_refused_total`. |
| `leep_land_skip_plans_total` | counter | `outcome` = `started`, `skipped` | Batch attempts that read their copies' skiplist rows ahead (ADR 0079), and those that did not because two plans were already running in the process; a skipped batch's copies read their rows one after another as before. |
| `leep_land_skip_plan_seconds` | histogram | none | Time one plan took to read its levels, one land-lane metadata call at a time. |
| `leep_land_skip_plan_wait_seconds` | histogram | none | Time a copy waited for its batch's plan before building its skiplist. Near zero means the plan finished behind the replays; close to `leep_land_skip_plan_seconds` means copies waited for it. |
| `leep_land_pipeline_total` | counter | `outcome` = `kept`, `discarded`, `fenced` | Batches whose first attempt replayed behind a committing batch (ADR 0072): `kept` went on to commit from that batch's head; `discarded` was dropped and redone from the ref because the commit ahead did not apply whole (a lost swap, a failed store, a land of it left to retry) or this server lost the ref's lease meanwhile; `fenced` waited because a changeset sweep was under way. `discarded` is rare with one server per ref; a steady share means other writers race the ref's swaps. All series exist from startup. |
| `leep_land_taken_ahead_total` | counter | none | Lands a batch took while a land that arrived before them waited for a later batch (ADR 0157): lands needing no merge, or whose change lost more often, taken first, or a land passed over twice taken before them. Rises when many clients change the same lines; stays flat on a ref with no conflict answer in the last 2 s, where batches keep arrival order. |
| `leep_land_batch_closed_early_total` | counter | none | Batches whose first attempt reached `--land-batch-replay-ms` of replay and handed the lands it had not reached back to the front of the queue (ADR 0072). Common means replays are slow (large merges, cold caches): batches then close by time rather than size. |
| `leep_text_merges_refused_total` | counter | none | Merges, rebases and lands refused because merging a file both sides changed would cost too much CPU (ADR 0122). Each answers 400 and names the file. |
| `leep_tokens_expiring_soon` | gauge | none | Tokens in the tokens file whose `expires` is within 7 days and not yet past. Refreshed every minute and on every load. |
| `leep_tokens_expired` | gauge | none | Tokens still in the tokens file whose `expires` has passed; requests with them get 401. |
| `leep_revocations_unmatchable` | gauge | none | Entries of `signed.revoked` that no token can have, so they revoke nothing; the log names them at each load. |
| `leep_token_expired_requests_total` | counter | `token` | Requests refused because their token had expired: an agent still using a token that ran out. |
| `leep_config_reload_total` | counter | `result` = `ok`, `error` | Config reloads (SIGHUP) by result; both series exist from startup (ADR 0024). |
| `leep_config_generation` | gauge | none | **Per process:** 1 at startup, plus one per successful reload, even when nothing changed. It resets on restart, so it differs between healthy servers that run identical config; do not alert on it. Use `leep_config_info` to compare servers. |
| `leep_config_info` | gauge | `fingerprint` | 1 for the fingerprint of the config in force, 0 for the ones this process ran before, so `leep_config_info == 1` has exactly one series per server. The fingerprint is 16 hex characters of a BLAKE3 over the parsed config (tokens with their authors and limits, trusted keys, review policy, `--require-signatures` and review refs, and the server-wide limit defaults), so it is the same on every server that runs the same config, across restarts, and does not change when a file is only reformatted or reordered. It holds no secret: tokens are already digests, keys are public, and the hash is truncated. It is also logged at startup and on every reload. |
| `leep_ready_checks_total` | counter | `store` = `meta`, `blobs`; `result` = `ok`, `error`, `timeout` | Checks made by `GET /v1/ready`, one per store per check. A check's answer is reused for 1 s, so calls within that second add nothing; all six series exist from startup. |
| `leep_config_last_reload_timestamp_seconds` | gauge | none | Unix time of the last successful load, including startup. |
| `leep_build_info` | gauge | `version`, `source` | Always 1; carries the server version and the build's `LEEP_BUILD_SOURCE` label (`unknown` when the build set none), so two builds of one version can be told apart. |
| `leep_schema_version` | gauge | none | Newest metadata schema migration applied (ADR 0023), read when the server opened the store. Servers sharing a database report the same value once all are upgraded. |

Seconds histograms use buckets from 1 ms to 10 s; `leep_land_attempts` uses
1 to 32 and `leep_land_batch_size` 1 to 64. The cache metrics are recorded by `CachedBlobStore` itself as it
serves requests (the gauges refresh on every read and write), so there is no
polling interval. With `--cache-bytes 0` there is no cache and the
`leep_blob_cache_*` series are absent.

### Suggested alerts

Every alert has a runbook in [RUNBOOKS.md](RUNBOOKS.md), linked from the rule's
`runbook_url`. `scripts/check-runbooks.sh` (run in CI) fails if a rule has
no section there or a section has no rule. The rules assume the metrics above,
the git mirror's own metrics for the `leep-mirror` group (see
[Git mirror](#git-mirror)) and, for the last groups, the backup
`--metrics-file`, the cron wrapper and node_exporter described in the runbooks.

The rules are in
[`deploy/prometheus/leep-alerts.yml`](../deploy/prometheus/leep-alerts.yml), the
only copy of them: load that file with Prometheus's `rule_files` instead of
copying rules out of this page. Its groups are `leep` (the server's metrics),
`leep-mirror`, `leep-backup`, `leep-cron`, `leep-host` and the optional
`leep-host-inodes`. The `leep-backup` and `leep-cron` rules fire through
`absent()` when their metrics are missing, so collect those metrics or leave
those groups out. Every rule's `runbook_url` points at
`https://git.example.com/leep/blob/main/docs/RUNBOOKS.md#<alert name in lower
case>`; replace the base URL with wherever you publish RUNBOOKS.md, for example:

```sh
sed 's#https://git.example.com/leep/blob/main/docs/#https://docs.internal/leep/#' \
  deploy/prometheus/leep-alerts.yml > /etc/prometheus/rules/leep-alerts.yml
promtool check rules /etc/prometheus/rules/leep-alerts.yml
```

Thresholds that depend on your agents and schedules, such as `LeepLandSlow`'s
25 s wait or `LeepBackupStale`'s interval, are comments in the file next to the rule.

## Several servers on one ref

Group commit batches the lands one server process receives (ADR 0032).
Without coordination, servers that share a metadata store race each other's
batches through the ref's compare-and-swap, and under load one wins every
swap while the others' agents wait tens of seconds (`docs/PERFORMANCE.md`,
"Several servers on one ref"). With `--land-coordination on` (ADR 0056) one
server per ref, the holder of the ref's lease in the `leases` table (scope `land`),
batches every land on it; the others forward lands to it over HTTP.

**Status.** Off by default. A single server, or SQLite, does not need it. For
several servers on one Postgres it removes the starvation (no agent stalled
in any bench run), but on one shared host it cost 9 to 25% of one server's
throughput (`docs/PERFORMANCE.md`). It will be recommended as the
multi-server default only after throughput is measured with the servers on
separate hosts at 95% of one server's or better. Until then the alternative
is to route `POST /v1/land` and `POST /v1/submit` to one instance at the
balancer (`docs/RUNBOOKS.md`, LeepLandExhausted). A submit lands too (ADR
0150): a rule for `/v1/land` alone lets small changes from `leep-mcp` land on
every instance. Where the rule cannot be extended, answer `/v1/submit` with
a 404 at the balancer, and clients send the parts separately; one that keeps
running (`leep-mcp`) tries the path again after a minute, then ever less
often, down to once an hour. Taking the 404 away is noticed as late.

```sh
leep-server --meta postgres://... --blobs ... --listen 0.0.0.0:7070 \
  --land-coordination on \
  --advertise-url http://10.0.3.7:7070/ \
  --peer-cidr 10.0.3.0/24
```

| Flag | Variable | Meaning |
|---|---|---|
| `--land-coordination on\|off` | `LEEP_LAND_COORDINATION` | Default `off`. Needs Postgres or SQLite, `--advertise-url` and an allow-list. |
| `--advertise-url URL` | `LEEP_ADVERTISE_URL` | Where other servers reach this one directly, not through the balancer. Checked at startup: the server fetches `URL/v1/health` and refuses to start unless the answer comes from itself. |
| `--peer-url-prefix P` | `LEEP_PEER_URL_PREFIX` | Repeatable (comma-separated in the variable). A land, with its client's token, is forwarded only to a lease address on one of these origins: write the scheme, the whole host, the port and a trailing slash, `https://leep-1.internal:7070/`. The address is compared parsed, so its scheme, host and port must equal the prefix's (a missing port is the scheme's default) and its path must start with the prefix's path. A host followed by a colon and no port, `http://10.0.3.7:`, allows every port of that host. A partial host is refused at startup with "does not name a whole host": an address such as `http://10.0.3.` (use `--peer-cidr` for a network) or the start of a name such as `https://leep-`, which raw-text matching used to accept for `https://leep-1.internal`; list each server's origin instead. |
| `--peer-cidr NET` | `LEEP_PEER_CIDR` | ...or whose host is an IP address in one of these networks. Requests from these networks (and from the IP hosts of the prefixes) are recognised as peers. |
| `--peer-allow-plain-http` | `LEEP_PEER_ALLOW_PLAIN_HTTP` | Allow `http://` to a host that is not a loopback or private IP address. Without it such a peer needs `https://`. |
| `--land-lease-ttl` | `LEEP_LAND_LEASE_TTL` | Default `2s`. Another server takes over a lease not renewed for this long; the holder itself stops trusting it one renew interval earlier (1.5 s by default). |
| `--land-lease-renew` | `LEEP_LAND_LEASE_RENEW` | Default `500ms`. At most half the TTL. |

**Peer networks.** `--peer-cidr` must cover the servers' own addresses and
nothing that forwards client traffic: exclude load balancers, ingress
controllers and sidecar proxies. A request that reaches a server from a
peer address with a `Leep-Land-Forward` header skips that token's
concurrency limit, so a client whose requests arrive through a proxy inside
a peer network could set the header itself and get round the limit. If the
servers sit behind a sidecar that connects to them over loopback, list the
sidecar-free addresses the servers use for each other, not `127.0.0.0/8`. An
allow-list of host names alone recognises no peer (names are never
resolved), which the server warns about at startup: forwarded lands are then
charged the concurrency limit twice, and a land reaching a server that no
longer leads is forwarded again.

**What it guarantees.** Correctness never depends on the lease: refs move
only by compare-and-swap, so two servers that both believe they lead are as
safe as two uncoordinated servers. The lease gives liveness: lands of a ref
are batched in one place, so no server's agents starve. A server takes a
ref's lease on the first land it receives for a ref nobody leads, renews it
every 500 ms in one statement for all its leases, releases it after 30 s
without a land, and releases all of them at the start of a graceful
shutdown. Lease calls use connections of their own (two on Postgres), so a
renewal never waits behind the data traffic of a busy pool. A SIGKILLed
leader's lease is taken over by another server once it has not been
renewed for the TTL; the crash test checks every agent lands again within
the TTL plus two seconds (`cargo test -p leep-e2e --test crash`).

**When the leader cannot be reached.** A server whose forward gets no answer
asks the leader again, or its successor once the lease changes, but never
batches the land itself while a live lease names another server: the land
may still be in that server's batch. After 30 s it answers 409, which
clients already retry. When the store cannot be read, a server forwards on
the last lease it read for as long as that lease's own time left lasts. It
batches locally only when no live lease is known and none can be taken (the
store is failing), counted in `leep_land_routed_total{route="uncoordinated"}`.
A server shutting down answers lands it no longer coordinates with 503
(`Retry-After: 1`), and `leep land` sends them again under their land id.

**Security.** A forward carries the client's own token to another server on
the allow-list, and the leader authenticates it and applies its own land
policy, so forwarding grants no identity. Tokens are sent only to addresses
on the allow-list, never through a redirect, and over plain http only to
loopback or private addresses unless `--peer-allow-plain-http`. Lease
addresses come from the metadata store, and anyone who can write it could
point a lease at another address; the allow-list bounds where a token can
go to the servers the operator listed. That is no new exposure: write access
to the metadata store already owns every ref of the repository. The store
holds no secret for coordination. The `Leep-Land-Forward` header is a hint:
from an allowed peer address it exempts the land from the per-token
concurrency cap (the sending server holds the permit) and stops it being
forwarded again; from anywhere else it is ignored. Rate limits are charged
on both servers.

**Rollout.** Servers from before this change do not read leases and keep
landing locally, racing the leader. During a rolling upgrade, keep routing
`POST /v1/land` and `POST /v1/submit` to one instance at the balancer, then
turn coordination on everywhere and remove the rule. Migration 0006 only adds the empty
`leases` table. To back out, set `--land-coordination off`; leases left
behind expire within the TTL.

A tier of dedicated landing servers (API servers that only forward, landers
that only lead) is future work; today every coordinating server can lead.

## Connections

The server bounds each connection itself, so a client that opens a
connection and sends nothing, sends a request slowly, or stops reading its
answer does not hold the server's resources for long. All four are flags;
`0` (or `off` for the cap) turns one off.

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--header-read-timeout` | `LEEP_HEADER_READ_TIMEOUT` | `30s` | Time to send a complete request head, counted from when the connection opens and, on HTTP/1.1, from the end of the previous request. A connection that misses it is closed without an answer, so it also closes HTTP/1.1 keep-alive connections idle that long. |
| `--idle-timeout` | `LEEP_IDLE_TIMEOUT` | `2m` | A connection with no request in progress for this long is closed gracefully (HTTP/2 gets a `GOAWAY`). |
| `--body-idle-timeout` | `LEEP_BODY_IDLE_TIMEOUT` | `60s` | A request body that delivers no bytes for this long fails the request. A response the client reads nothing of for this long is dropped and its connection closed, which releases the read-class permit and the token's concurrency slot the response held ([Expensive read limits](#expensive-read-limits), [Request limits](#request-limits)). |
| `--max-connections` | `LEEP_MAX_CONNECTIONS` | `10000` | Connections served at once. For a further one, an idle connection is closed ([below](#connections)). While there is none, new ones wait in the kernel's listen backlog. Keep it under the process's open file limit. |

`--request-timeout` bounds the time to the response head; a large response
then streams for as long as the client keeps reading, and
`--body-idle-timeout` bounds only the pauses. A proxy in front should keep
its own idle timeouts at or below these, and its upstream keep-alive
timeout below `--header-read-timeout`, so it does not send a request on a
connection the server is closing. With every slot in use that is not
enough: connections idle for five seconds can be closed then, and a proxy that
sends a request on one at that moment answers its client `502`. The remedy
is enough slots, below. A response cut off by
`--body-idle-timeout` counts in `leep_http_response_body_idle_total`.

**Sizing `--max-connections` for large fleets.** Each agent or `leep`
process that keeps its connection alive holds one slot between its requests,
as long as there are slots to spare. So a fleet needs about one slot per
live agent, plus the other servers, metrics scrapers and a quarter again for
reconnects. The default of 10,000 is enough for about 8,000 agents on one
server. For 20,000 agents, either run one server with
`--max-connections 25000` and an open file limit above that plus its
database pool (`ulimit -n 65536`, or `LimitNOFILE=65536` in the systemd
unit), or put several servers behind a load balancer with their caps adding
up to the same.

At the cap, a new connection takes the slot of one that has been idle for
five seconds or more (`leep_connections_gave_way_total`): first one that has
sent no request, or only got answers that need no token (health checks,
sign-in, `401`, `413`), then the longest idle. Its client connects again for
its next request. Without a tokens file nearly every caller counts as at
work, so there the order is as before. A caller refused with `Retry-After`
keeps its connection until it was to be back, within `--header-read-timeout`.
One that is still sending a request head after five seconds loses its slot
the same way, whatever `--header-read-timeout` allows. While no connection is
idle for that long, new ones wait in the kernel's listen backlog. On Linux it
holds `net.core.somaxconn` of them (4096 by default since Linux 5.4, 128
before), set per network namespace, so per container; the server asks for
more than that, and a higher setting takes effect when it starts. A caller
past it gets no answer to its connect, and `leep` gives up after 10 s. One
that waits is connected and may have sent its request, so it sees a slow
answer, and a timeout of its own no longer means that nothing was sent: the
request may still be carried out. A land with a land id is safe to send
again. Each time the server finds every slot in use it counts
`leep_connections_at_cap_total`, and it logs a `WARN` naming
`--max-connections` at most once a minute. A counter that keeps rising means
the cap, not the server's speed, is limiting the fleet: it works on with too
few slots, but a fleet should not run that way.

A request can meet a connection that is just being closed, as at any idle
timeout, but at the cap after five idle seconds instead of thirty. The window
is about one round trip, longer if the network loses the request: one that
has arrived complete is answered, however busy the server is. `leep` sends
again by itself what is safe to repeat: reads by `GET`, `/v1/context`, blob
uploads and the check for missing ones, a changeset's create, a small change
sent in one request (by its separate requests) and a land with a land id,
which `leep land`, the MCP server and the git mirror always send. A server
also asks again when a land it forwarded got no answer. The rest ends in an
error that does not say whether it was carried out: moving, creating or
rebasing a ref, reviews, signatures, checks, notes, sessions, review
requests, merges and rebases, a create with `squash_of`, and a land another
client sends without an id.

## Request limits

Limits are per token (ADR 0020; settings in [DEPLOY.md](DEPLOY.md#request-limits)).
A refused request is a `429` (rate or concurrency) or `413` (size), counted in
`leep_requests_limited_total{reason,token}` and `leep_http_requests_total`, and
logged at DEBUG only (`RUST_LOG=leep_server=debug`), so a runaway client cannot
flood the log. The client sees `Retry-After`, and `leep` retries a throttled
read a few times.

Tuning:

- Start generous and tighten. `leep_requests_limited_total` shows who hits a
  limit; set `--rate-limit` at about twice a token's steady rate and
  `--rate-burst` at the largest legitimate burst. A checkout or `leep sync` of
  a large tree makes tens to hundreds of reads in a second, so too small a
  burst throttles ordinary use; agents making many small commits are better
  served by a high burst than a high rate.
- `rate` counts requests, not cost. A search or blame request costs far more
  than a ref read; the concurrency cap, which bounds how many run at once, is
  what protects the server from those. Pick it near the number of cores you are
  willing to give one token. A slow upload holds its slot for the whole
  request, up to `--request-timeout`.
- Give a token that legitimately lands for many agents (a CI or merge bot)
  its own entry with higher limits or `"unlimited"`, rather than raising the
  default for everyone. `land` retries lost races itself; throttling it
  stretches that loop.
- Read tokens rarely need bodies above a few KiB (`POST /v1/blobs/missing` takes
  about 70 bytes per hash), so `--read-max-body-bytes 1048576` is a safe
  default.
- A sustained rate of `reason="rate"` means the limit is too low or an agent is
  in a retry loop: check the token's name against the agent. `reason="concurrency"`
  with a low request rate means slow requests are piling up (a cold search index,
  a slow blob store); look at `leep_http_request_duration_seconds` before raising
  the cap. `reason="size"` is almost always a client bug.
- State is per process and resets on restart. With several servers behind a
  balancer each applies the whole limit, so divide the target by the number of
  servers, and balance by token if you can.
- Anonymous mode keys by peer address; behind a proxy that is one bucket for
  all clients (see DEPLOY.md). The table holds 4096 addresses, idle ones are
  evicted, and extra active clients share one entry, so memory does not grow
  under a flood of spoofed or rotating sources.
- Signed tokens each get the server-wide defaults, keyed by name (tokens of
  one name share one budget, whatever their role), in a table
  bounded the same way. In the metrics they share the label `token="signed"`.
  Refusals by the budget that all agents below one root share have
  `token="agents"`, and the client's message says so. Raise
  `agents_limit_factor` on that root's entry if its fleet is meant to be that
  busy.
- Limits do not apply to `GET /v1/health`, `GET /v1/ready` or to unauthenticated requests
  (which fail with 401 without costing a token anything); rate-limit those at
  the proxy.

### Body limits and the in-flight budget

Unlike the per-token limits these are always on (ADR 0020, "Server-wide body
limits"). A blob upload over `--max-blob-bytes` (default 256 MiB) or any other
body over `--max-json-body-bytes` (32 MiB) is a `413`, before anything is read
when the length is declared and as soon as it is exceeded when it is not. Every
request with a body also holds its `Content-Length` of `--max-inflight-bytes`
(1 GiB) until its handler is done; one that declares no length holds the blob
cap for a blob upload and 1 MiB for anything else. One that would go over is a
`503` (code `unavailable`) with `Retry-After: 1`. With a tokens file, one token may hold at most a
quarter of the budget (or one request of the largest cap, if that is more);
past its share it gets `429` (`rate_limited`), while other tokens go on in what
is left. By default that is three quarters. With `--max-inflight-bytes` at 512
MiB and the default blob cap a token's share is half, and with a cap as large as
the budget it is all of it: then one token can hold up every other. Keep the
budget at four times the largest cap or more where tokens must not. Both
refusals carry `Leep-Refused: body-budget`, and `leep` waits up to 5 minutes for
room. A fleet that shares one token shares its part too; agents with tokens
of their own do not. Bodies are held in memory
while they are hashed and stored, so the budget bounds that memory whatever the
number of clients. Requests without a valid token are refused before they hold
anything.

A batch of blobs (`POST /v1/blobs/upload`, ADR 0134) is capped at the smaller of
8 MiB and `--max-blob-bytes`. Clients fill batches up to 8 MiB, so with
`--max-blob-bytes` under 8 MiB the first batch larger than it is a `413`: the
client says so once and sends the rest of that command's blobs one `PUT` each.
Commits whose new small files fit under the cap still batch; larger ones lose
batching on such a server.

A small change sent whole (`POST /v1/submit`, ADR 0150) is capped at the
smallest of 1 MiB, `--max-blob-bytes` and `--max-json-body-bytes`; past it the
client sends the parts separately. It gives its share of the budget back
once its files and changeset are stored, before its land waits its turn. It
counts as three writes against a token's `rate`, the upload, create and land
it replaces: it goes once one is there, and the requests after it wait for the
rest. A proxy that allows, refuses or routes paths must treat it as
`/v1/land`: it moves refs. One that caps bodies under about 256 KiB costs each
larger call a wasted upload and a read of the ref's log, as its 413 does not
say that the server got nothing: raise the cap, or set `LEEP_SUBMIT=0`.

- Memory: plan for `--cache-bytes` plus `--derive-cache-bytes` plus
  1.35 times `--batch-frame-cache-bytes` plus
  `--max-inflight-bytes` plus a few hundred MB, and set the budget to fit the
  container. [Memory per process](#memory-per-process) has the parts. With 1 GiB of budget, four maximum-size uploads run at once; real
  uploads are mostly a few KB, so thousands do.
- `leep_request_body_bytes_in_flight` near `leep_request_body_budget_bytes`
  means uploads are queuing for memory. If it sits there with few requests per
  second, clients are uploading slowly (a slow link, or a client trickling a
  large declared body) and holding their share for up to `--request-timeout`.
  No token can hold more than its share (above, a quarter by default);
  `reason="principal"` refusals name the token in the DEBUG log, and per-token
  `concurrency` bounds it further.
- `leep` sends a request refused with `Leep-Refused: body-budget` again for up
  to 5 minutes, its tries included. That is for each request, and a command as
  a whole has no limit. Past it `leep` reports a server error, or
  `rate_limited` for a token past its share (exit status 3 for both), and running the command again uploads only what is missing. A refused upload
  also halves how many files that commit sends at once. A proxy that takes
  bodies whole makes each try cost the whole file, and `leep` then tries less
  often ([DEPLOY.md](DEPLOY.md)). The MCP server gives an upload three tries within 10 seconds and reports any other at once;
  for a token past its share it tries a read four times and a write once, so
  give agents on MCP tokens of their own.
- `--max-body-bytes` (512 MiB) stays a ceiling on every route; a cap above it
  has no effect. A cap above the budget stops the server at startup, since
  such a request could never be admitted.

### Expensive read limits

Each class of expensive read has a concurrency limit for the whole server,
whatever the token (ADR 0060, section 1). Per-token limits cannot do this: a
fleet of agents each running one search is within every token's limit while
the searches take every core the lands need. Measured on all of Linux, a
warm search costs about 0.45 s of CPU, and on a two-core host the swarm's 20
to 30 s searches were CPU queueing.

| Flag / env | Default | What it bounds |
|---|---|---|
| `--read-concurrency CLASS=N\|off` / `LEEP_READ_CONCURRENCY` (comma-separated) | `search` and `land_check` = half the cores, at least 1; `blame` = the cores, at least 2; `log_filtered` = twice `blame` (on two cores: 1, 1, 2 and 4) | Requests of a class running at once. Repeatable; a later setting of a class wins. `search` is `GET /v1/search/{rev}` and `POST /v1/context` (ADR 0097: one permit covers the whole pack, its searches, path logs, last-change reads, ref checks and culprits, which then take no `log_filtered` permit; a pack scans at most 128 MiB of blobs, four 32 MiB searches, against a plain search's 256 MiB, and ends within 2 s; with `search=off` only the per-token rates bound packs); `blame` is `GET /v1/blame/{id}` and `GET /v1/log/{id}/lines` (ADR 0144: the same walk); `log_filtered` is `GET /v1/log/{id}` with a non-empty `path`, an `author` or an `extra`, `GET /v1/last-change/{id}` (ADR 0074), `GET /v1/refs/{name}/checks` and `.../culprits` (ADR 0091), and `GET /v1/refs/{name}/overlaps` (ADR 0140). `land_check` is `POST /v1/land/check` (ADR 0060 section 3), a land's replay without the land. `diff_large` accepts only `off`, which is what the server does for it; a number for it stops startup. |
| `--search-pool-permits N\|off` / `LEEP_SEARCH_POOL_PERMITS` | a quarter of `--meta-pool-size`, at least 1 (4 for a pool of 16) | Directory opens of all searches that read the metadata store at once. Each holds up to two connections, so searches together hold at most half of the pool and lands and ref reads keep the rest. |

- A search, blame or filtered log that finds every permit of its class in
  use is refused at once, never queued, before it reads any store:
  `503`, code `unavailable`, `Retry-After` and `Leep-Refused: read-class`.
  `Retry-After` is the class's median request time over its last 64
  requests, divided by its permits and rounded up, between 1 and 10 s.
  10 s is the CLI's longest wait: `leep` retries a refused `GET` up to four
  times with up to 50% jitter, and the MCP server hands the refusal back to
  the agent as a retryable error without waiting.
- The permit is held until the response body is sent, or the client goes
  away or `--request-timeout` drops the request. A UI that searches as the
  user types should cancel the request it replaces (the permit is released
  on cancel) or debounce, rather than raise the class: an overlapping
  request is refused for at least 1 s. Cores are the limit: the
  count is `available_parallelism`, which follows the container's CPU quota
  on Linux.
- Never limited: lands, ref reads (`/v1/refs`, `/v1/resolve`, `/v1/reflog`),
  trees, files, blobs, changeset creates, a log with no path, author or
  extra filter, `GET /v1/health` and `GET /v1/ready`. Limits are per process, so N servers run up to N times a
  class's permits.
- Tuning. `leep_read_class_in_flight` at `leep_read_class_permits` with a
  rising `leep_read_class_shed_total` means that class's reads wait for
  cores or connections. A blame or path log also holds its permit while it
  waits for the indexer (`--index-wait`), so a lagging index shows as
  blame and log shedding; fix the lag, not the class. A search does not: it
  gives its permit to other searches for the wait and takes the next one
  that frees after it, ahead of new searches, whether or not the index has
  caught up. If none frees within `--index-wait` again (or before the
  request's time is up) it is refused as a full class refuses. Many clients
  that send no `Leep-Indexing` header so queue behind each other after
  their waits, and new searches are refused meanwhile: update the clients,
  or lower `--index-waiters`. On a
  host whose lands are idle, raise the class; on a busy one, add query hosts
  (ADR 0058's split). A pool permit that waits shows as search latency, not
  as refusals; raise `--search-pool-permits` only with `--meta-pool-size`.
- To back out, set `--read-concurrency search=off` (or `blame=off`,
  `log_filtered=off`; and `--search-pool-permits off`) and restart. Nothing persisted depends on
  either. Balancers must not count these 503s against a backend (see
  [Indexing a large history](#indexing-a-large-history), "Balancers").

### Land admission

A ref's lands are replayed in batches, one after another: the server that
batches the ref takes every waiting land, up to 64, replays them onto the
head and moves the ref once, and lands that arrive meanwhile wait for the
next batch. Without a bound the queue grows until clients time out and
send their lands again into the same queue: in the swarm at 2,000 agents on
two cores, lands waited 27.5 to 30 s against a 30 s client timeout and
10,300 to 15,300 were resent per run (`docs/PERFORMANCE.md`, E5 and E5b).
`--land-queue-seconds` bounds the wait in seconds (ADR 0068), or
`--land-queue-batches` in batches (ADR 0060, section 2).

| Flag / env | Default | What it bounds |
|---|---|---|
| `--land-queue-seconds D\|off` / `LEEP_LAND_QUEUE_SECONDS` | `15s` | How long a land may wait in its ref's queue: the batches that fit in `D` at the ref's moving batch time (the interval between batch ends), never fewer than 2. Until the ref's first batch ends there is no batch time and it refuses nothing, so a herd arriving at a fresh server is admitted (ADR 0072; it counted 1 s per batch before). A count of batches lets 64 times more wait through at full batches than at single ones and does not follow the server's speed; this does. About half of the shortest land timeout among the clients (`leep` waits 300 s). |
| `--land-queue-batches N\|off` / `LEEP_LAND_QUEUE_BATCHES` | unset | Batches a land may wait behind, its own included, instead of `--land-queue-seconds` (giving both is an error). The queue holds the waiting lands over `--land-max-batch`, rounded up, plus one while a batch replays; a land that would wait behind more than `N` is refused. A land that joins a batch still filling is admitted, since it waits no longer than the lands already in it. Before ADR 0068 this was the bound, `4` by default; set `4` to keep that. |
| `--land-max-batch N` / `LEEP_LAND_MAX_BATCH` | `64` | Lands one batch takes (1 to 4,096). Larger batches move the ref and write a pack once for more lands, and make a land wait longer behind the batch before it. |
| `--land-batch-replay-ms N\|off` / `LEEP_LAND_BATCH_REPLAY_MS` | `200` | Milliseconds of replay after which a batch's first attempt takes no more lands; the rest go back to the front of the queue for the next batch (ADR 0072). Slow replays then close a batch early instead of holding its last land behind 64 of them, at the cost of more, smaller batches: more ref moves and packs, each ref log write smaller. `off` bounds batches by `--land-max-batch` alone. |
| `--land-pipeline on\|off` / `LEEP_LAND_PIPELINE` | `off` | Replay the next batch onto the head a committing batch will leave while its commit runs, and commit it after (ADR 0072). A commit that does not apply drops the batch behind it, which is redone from the ref. The answers are the same either way. Off by default: with 256 agents landing on one ref at once it took about 9% less time on 8 CPUs (three runs, two malloc arenas), and with the server on two CPUs of one core it gained nothing. |

How a land is replayed onto a moved head (ADR 0066):

| Flag / env | Default | What it does |
|---|---|---|
| `--land-fast-path on\|off` / `LEEP_LAND_FAST_PATH` | `on` | Copy a land without a merge when nothing the ref changed since its base touches its paths. The answers are the same either way; `off` is for comparison. |
| `--lazy-create-trees on\|off` / `LEEP_LAZY_CREATE_TREES` | `on` | A create stores no tree node: its tree is built in memory to check it and hash it, and derived from the first parent's tree when something reads it (ADR 0069). A land that moves a ref to such a changeset as it is stores its tree first. The answers are the same either way; `off` stores every create's tree, for comparison. A server may switch at any restart: either setting reads trees written under the other. |
| `--land-conflicts merge\|strict` / `LEEP_LAND_CONFLICTS` | `merge` | `merge` merges a file both the ref and the land changed three ways; `strict` answers every such file as a conflict, which the client resolves on the new head. |
| `--strict-land-ref REF` / `LEEP_STRICT_LAND_REFS` | none | Refs that are `strict` whatever `--land-conflicts` says. Repeatable. |

- A refused land gets `503`, code `unavailable`, `Retry-After` and
  `Leep-Refused: admission` at once, before its changeset is read.
  `Retry-After` is the refused land's turn (ADR 0156): when the next slot
  frees, or later when as many refused lands were already told to come back
  by then as the ref lands in that time and half again, but at most 10 s. A
  land asked for again before its turn keeps the one it has. The next slot
  frees after the replaying batch's remaining time, taken as the ref's recent batch time (more than one batch only if the
  bound was lowered). Either is rounded up, between 1 and 30 s (half of the
  60 s a batch may run, ADR 0066; it was 10 s, which sent clients back while
  20 s batches still ran). Nothing is queued or recorded, so the land may be
  sent again,
  with or without a land id. A keyed land whose id the ref already recorded
  is answered from the record instead (one indexed read), so a client
  whose first send landed is not refused while the queue stays full.
- Lands already queued are never dropped. The bound is judged by the
  server that batches the ref: the lease holder with
  `--land-coordination on`, which counts forwarded lands like its own. A
  follower relays the leader's 503 with its headers and never lands it
  itself. When a leader loses its lease, its queued lands are routed again
  and go through the new leader's admission, where they can be refused.
- `leep land` waits the `Retry-After` plus up to 50% jitter and sends the
  land again under the same land id until the next wait would pass 300 s
  of waiting in all (60 s before ADR 0156), saying so in one stderr line per
  refusal, then exits 3 and keeps the land pending for the next `leep land`.
  The MCP server returns a retryable tool error with `retry_after`. Older clients report the 503 as an error.
- A land sent with a `human` token may wait behind one batch more than
  the bound (`PRIORITY_HEADROOM` in `leep-derive/src/land.rs`), so a
  person's land still gets in while agents keep their ref's queue full.
  Each one admitted past the bound counts in
  `leep_land_admitted_priority_total`. Agent tokens and servers without
  auth get the bound as before.
- **Default.** `--land-queue-seconds 15s` (ADR 0156; `5s` before). A herd of
  20,000 agents then waits in line instead of asking again and again. Before
  ADR 0068 it was `--land-queue-batches 4`, from the E5c swarm
  (`docs/PERFORMANCE.md`), whose numbers follow: a land is
  refused only when more than four full batches (256 lands) are already
  queued for its ref, which is out of reach below about 200 concurrent
  writers on one ref, so small deployments never see it. On a two-core VPS
  with Postgres and a 30 s client timeout, at 500 agents throughput was
  unchanged against `off` and no client timed out; at 2,000 agents mean
  lock wait fell from 27 s to 11 s and land timeouts from about 15,000 to
  about 250 per 120 s run, for about 88k refusals that clients sent again.
  Clients older than #143 do not resend a refused land: set
  `--land-queue-batches off` until they are upgraded.
- **Tuning.** A land waits about one batch time per batch ahead of it, so
  `N` full batches should take about half the clients' land timeout (15 s
  for a 30 s timeout, as the swarm's agents use). A full batch takes about
  64 divided by the ref's lands per second. Lower `N` for shorter client
  timeouts and raise it for faster servers or refs that land more often.
  `N = 1` is for tests only: it admits lands only while no batch replays,
  which collapses each batch to about one land.
  Watch `leep_land_queue_batches` (pinned at `N` means the bound is doing
  the work), `leep_land_admission_refused_total` against `leep_land_total`,
  and `leep_land_lock_wait_seconds`, which should stay near the bound: a full
  queue is about 15 s of waiting by default.
- Refusals are not failures: `LeepServerErrors` and `LeepLandErrors` do
  not count them, and balancers must not count them against a backend
  (they carry `Leep-Refused`). Refusing is the bound shedding load, so
  [LeepLandAdmissionRefusing](RUNBOOKS.md#leeplandadmissionrefusing)
  fires only when more than 10% of lands are refused for 15 minutes and
  admitted lands also average more than 25 s, which is 10 s over a full queue
  at the default (keep it under your agents' land timeout).
- To back out, set `--land-queue-batches off` and restart. Nothing
  persisted depends on it.

## Config reload

`kill -HUP` re-reads the tokens, signing keys and review policy files (ADR 0024;
procedure and what is covered in [DEPLOY.md](DEPLOY.md#reloading-config)).
Watch it with:

- Logs: `SIGHUP: reloading config`, then `INFO` lines per change (`tokens
  changed`, `request limit state updated`, `trusted signing keys changed`,
  `protected refs changed`, `review rules changed`, `checks policy changed`)
  listing names and counts,
  then `config reloaded` with the new `generation` and the `fingerprint` (and
  `previous_fingerprint`) of the config now in force; the fingerprint is also
  logged at startup (`config loaded`). On failure a single `ERROR`
  `config reload failed; keeping the previous config` carries the file and the
  reason. Tokens and digests are never logged.
- Metrics: `leep_config_reload_total{result}`, `leep_config_info{fingerprint}`,
  `leep_config_generation` and `leep_config_last_reload_timestamp_seconds`.
  Alert on any `error`, and on servers whose `leep_config_info` fingerprints
  differ for longer than a rollout takes. The fingerprint depends only on what
  the config contains, so a restart, or a reload that changed nothing, never
  causes a difference. `leep_config_generation` is a per-process count that
  resets on restart; read it to see whether *this* server reloaded, not to
  compare servers. Runbooks:
  [LeepConfigReloadFailed](RUNBOOKS.md#leepconfigreloadfailed),
  [LeepConfigSkew](RUNBOOKS.md#leepconfigskew).
- A reload that logs `changed=false` found the files identical to what was
  running. Check that the file you edited is the file the server was started
  with (`LEEP_TOKENS_FILE` and friends), and, in a container, that you mounted
  the directory.

After a failed reload the server is healthy but its config is stale: a token
you meant to revoke still works. Treat `LeepConfigReloadFailed` as urgent when
the edit was a revocation. A failed reload never leaves a half-applied config;
fix the file and send SIGHUP again, or restart (which applies the same checks
and refuses to start on a bad file). A restart is needed only for flags and
listeners.

Revocation is immediate for new requests. A request admitted before the swap
finishes, at most `--request-timeout`; to cut one off sooner, restart.

## Ref log

Every ref create, move and delete is recorded in the `ref_log` table of the
metadata store (ADR 0018), by the same transaction that changes the ref. Read
it with `leep reflog [REF]` or `GET /v1/reflog` (a read token is enough). The
table is created by the schema migrations (see [Upgrading](#upgrading)) when a
server first opens an existing database, and starts empty: refs that moved
before the upgrade have no history. Upgrade every server before relying on it; an older server still
running moves refs without writing entries.

The log is never pruned, and it needs no maintenance: a row is about 150 bytes
and is written only when a ref moves, so even a swarm landing every second
adds a few tens of MB a year. Include `ref_log` in metadata backups, since it
is the only record of how refs moved. Entries name changesets, which are never
deleted, so `leep-server gc` is unaffected and a ref restored with `leep undo`
always points at an existing changeset. Postgres serializes the final insert of
each ref move with an advisory lock (key 7164738) so `seq` follows commit order;
it is held for the length of one insert.

A land that names itself with a `land_id` (ADR 0057; `leep land` and
`leep-mcp` always do) has the id stored in its entry. That is how a retry of
the land, however late, is answered with the original result instead of
landing twice, so the ids are kept with the log: about 120 more bytes per
keyed land, index included. Never prune or rewrite `ref_log` by hand; a
removed entry takes its id with it, and a retry older than that falls back
to the landed-copy scan, which only sees the last 1024 changesets.
`GET /v1/reflog` shows the id as `land_id`, with `land_changeset` (the
changeset the land asked for; `new` is it or its rebased copy), and
`leep reflog` prints it as `land=ID`, so a client's land can be found in the
log by the id it sent.
`leep_land_recorded_total` counts lands answered from a recorded id: a
steady rate means clients are retrying lands that had already applied
(timeouts, restarts), which is expected in small numbers.

### Protected refs and the log

The log records how a ref moved; it does not stop a move. A write token can
reset or delete any ref no land policy covers, and the log is then the way to
find and undo it. Refs that must never go backwards (`main`, release branches)
belong in `--protect-ref` (`LEEP_PROTECT_REFS`) if no signature or review
policy names them already ([DEPLOY.md](DEPLOY.md#protected-refs)): such a ref
only moves forward and cannot be deleted through the API, and a refused move
writes no entry. The startup line `land policy protects refs` lists every
protected ref, whichever flag or file protects it. Moving a protected ref back
by hand needs the metadata store itself; prefer `leep revert` and a land.

## CI checks and known-good refs

The server keeps `green/<ref>`, the newest changeset on `<ref>`'s
first-parent chain that passed every required check, for each ref of the
checks policy (ADR 0091; setup in [DEPLOY.md](DEPLOY.md#ci-checks-and-known-good-refs)).
Nothing about landing changes: lands never wait for CI, and agents keep
basing work on the head. Deploys, release cuts and anyone who needs a
tree that builds read `green/<ref>` (`leep checkout green/main`).

**Setting up CI.** For each required check, make a write token with
`"checks": ["<name>"]` and `"review": false`, one token per check name, and
give it only to the CI job that runs that check. After each land, CI tests
the ref's head and posts the outcome for that exact changeset:

```sh
head=$(leep --json log -n 1 main | jq -r '.entries[0].id')
# ... check out $head and run the tests ...
LEEP_TOKEN=$CI_TEST_TOKEN leep checks post "$head" test pass --url "$RUN_URL"
```

Post for the id you tested, never for a name like `main`, which may have
moved meanwhile. Results are keyed by changeset and never carried across
rebases. A rerun replaces the earlier result. The pass that completes a
changeset's required checks moves green, and the answer lists it under
`promoted`. A result for a changeset that never landed on the ref, or is
off its first-parent chain, or is below green, promotes nothing. CI may
skip changesets: a pass on a later head promotes past them.

**Reading it.** `leep checks ref main` shows green, how many changesets it is
behind, and whether the head is red (exit 1). Red means the newest changeset
above green that has a result for a required check failed one. `leep checks
culprits main` lists the suspects: the lands in the range above green,
newest first, with who landed them, who created them and the paths they
changed. It is a list to look through, not a verdict. A land whose test fails
only together with a later land shows that later land too, so a planted
tripwire can frame an innocent land. Match the failing test's files against
each suspect's paths, rerun on a candidate, then `leep revert` and land.
`--good REV` looks below green, and `--bad REV` stops at an earlier failure.
The list is paged (`-n`, 100 by default, at most 500; `--before` continues),
and finding `--bad`'s land reads at most 1,024 ref moves (it says when it
gave up). Both `leep checks ref` and `culprits` count against the
`log_filtered` read class.

**Forward-only.** Every ref in the checks policy is protected as a review ref
is. It only moves forward and cannot be deleted through the API, because a
ref rewound below green would leave green ahead of it for good: green moves
only forward and only to changesets on the ref. Such a ref is therefore
never a `rebase-onto` target, so a git-primary mirror ref (`--primary git`)
cannot have a checks policy. `green/<ref>` itself refuses every land, move,
`leep undo` and delete with 422 `promotion_only`, and its ref log entries
(operation `promote`) name the token whose result completed the checks.
No client can create or move any `green/` ref, in the policy or not.

**Results pin changesets.** A changeset with a check result is a GC root.
The server takes results only for changesets some ref holds on its
first-parent chain. To unpin old ones, `leep-server repair drop check-v1`
drops every result; CI posts new ones as it runs.

**Changing the policy.** Edit the file and SIGHUP. When the policy changed,
the server walks each ref's head down to green (at most 1,024 changesets)
and promotes to the newest changeset that already has every required pass.
Dropping a flaky required check therefore unblocks green at once (log line
`promoted known-good ref on loading the checks policy`); the same happens at
startup.

**Recovering green after a database rollback.** If an admin restores the
metadata store, or rewinds the ref by hand, to a point below green, green
is off the ref's history: `leep checks ref` shows it `off the head's
history` and it never moves again. To recover:

1. Remove the ref from the checks policy and SIGHUP. `green/<ref>` may then
   be deleted.
2. Delete it with `POST /v1/refs/green/<ref>` (`leep branch -D
   green/<ref>`). Creating or moving a `green/` ref is refused even outside
   the policy, so delete it rather than move it.
3. Put the ref back in the policy and SIGHUP. The catch-up promotes green
   from the stored results.

### Requiring checks on review refs

Review refs come and go too fast to list one by one, so the checks policy
takes patterns: a ref name prefix ending in `*`. To have every review ref
require `test` and `clippy`:

```json
{ "refs": { "main": { "required": ["test", "clippy"] } },
  "patterns": { "review/*": { "required": ["test", "clippy"] } } }
```

Write the file atomically and SIGHUP (the log says `checks policy changed`;
at startup, `refs matching these patterns report their missing required
checks`). The checks policy needs `--tokens-file`; give CI one token per
check name as above. A ref takes its exact `refs` entry if it has one, else
the longest matching pattern (`review/docs-*` before `review/*`). Known-good
refs and tags never match.

Patterns **only report**. They keep no `green/<ref>`, protect nothing (a
review ref can still be moved back and deleted after its squash) and never
refuse a land, whatever is missing or red. What changes is what agents see:

- `leep checks ref review/x` lists `required: clippy, test`, `missing on
  the head: clippy (no result yet)` until CI posts for the head, and
  `review/x is red since ID (CHECK)` (exit 1) once a required check fails.
- `leep checks status [REV] [--ref REF]` compares the changeset's results
  with what the target ref (or `--ref`) requires: `required for review/x
  (by pattern review/*): clippy, test` and `missing: clippy`.

CI posts for review heads as it does for `main`: test the head of the
review ref after each land and `leep checks post ID CHECK pass|fail`.
`leep checks pending --ref 'review/*'` lists the review heads that still
lack a result for the checks the CI token may post. A
result is keyed by changeset, so the squash that later lands on `main` is
a new changeset and is tested there again. Nothing makes a land wait for
checks (ADR 0091); a missing or failing check is information, not a gate.

### Checking many refs on one small box

An agent acting as CI for a swarm, or one small runner, often has to run
the checks for a dozen review refs on a machine with a few cores and a
limited disk. The disk fills first: with cargo's defaults, 15 refs used
about 58 GB in 40 minutes and the builds died with `No space left on device
(os error 28)` or `rustc-LLVM ERROR: IO failure on output stream`. Sharing
one target directory between checkouts does not fix it: cargo still builds
every workspace crate once per checkout path, two agents on one target dir
wait on each other's lock, and the e2e tests run the binaries in
`$CARGO_TARGET_DIR`, so a shared one tests another checkout's build and
posts results that are not this ref's. The one recipe: **each agent, or
each ref an agent checks, gets its own checkout and its own
`CARGO_TARGET_DIR`, and deletes both when it is done.**

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# Optional, and of no use with a new target dir per ref (see below).
# export RUSTC_WRAPPER=sccache SCCACHE_DIR="$HOME/.cache/sccache" SCCACHE_CACHE_SIZE=10G

for ref in review/a review/b; do
  (
    work=$(mktemp -d "${TMPDIR:-/tmp}/leep-ci.XXXXXX")
    trap 'rm -rf "$work"' EXIT                   # checkout and build output go with this ref
    export CARGO_TARGET_DIR="$work/target"       # this ref's alone
    leep init --ref "$ref" "$work/src" && cd "$work/src" || exit 1
    head=$(leep --json status | jq -r .base)     # post results for this id, not the name
    cargo fmt --all -- --check &&
      scripts/check-version.sh && scripts/check-runbooks.sh && scripts/check-adr-numbers.sh &&
      cargo clippy --workspace --all-targets -- -D warnings &&
      cargo build --workspace &&
      cargo test --workspace --exclude leep-e2e &&
      cargo test -p leep-e2e --test e2e --test events --test admission --test ready \
        --test reload --test verify --test mirror
    echo "$ref $head exit=$?"
  )
done
leep cache prune                                 # Leep's own object cache (docs/CLI.md)
```

Run `scripts/check-adr-numbers.sh --refs main` once, in any of the
checkouts, to compare ADR numbers across all the review refs. Refs may be
checked in parallel, one subshell each, as far as the disk allows: each
holds one target dir (a few GB with the settings below, plus the test
executables while the tests run: see "Test executables in batches") only
while it runs.

- **Delete it when done.** The `trap` removes the checkout and the target
  dir however the checks end, a failure or Ctrl-C included. An agent that
  builds outside such a loop does the same: `export
  CARGO_TARGET_DIR=$(mktemp -d)/target` when it starts, `rm -rf` of that
  directory when it finishes, and never a directory another agent uses.
  These target dirs are for checks. Build a binary you deploy or label in
  a target dir of its own, from a clean checkout, as
  [DEPLOY.md](DEPLOY.md) says (labelling builds). Output reused from
  another checkout can carry that checkout's label, or no label.
- **`CARGO_INCREMENTAL=0`.** Incremental caches only pay off when the same
  crate is rebuilt in small steps; CI builds each version once, and the
  caches are most of the growth.
- **`CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_PROFILE_TEST_DEBUG=0`.** The test
  binaries with debug info are most of `target/`. GitHub CI keeps
  `line-tables-only` for file:line in backtraces; on a small box, rerun a
  single failing test with `CARGO_PROFILE_TEST_DEBUG=line-tables-only`
  when you need them.
- **sccache needs the same target path each time.** With
  `RUSTC_WRAPPER=sccache` (and incremental off, as above), a second build in
  a target dir of another path took none of its 354 Rust compilations from
  the cache; with the dir emptied and built again at the same path, 293 of
  the 354 came from it. So it does nothing for the loop above, where every
  ref gets a new path. It helps an agent that checks refs one after another:
  use one fixed path, such as `CARGO_TARGET_DIR=$HOME/leep-target`, and
  delete it between refs. Two runs must never share it at once, so hold a
  lock for the whole run, from the first build to the last test: the e2e
  tests run the binaries in that directory, and another run's build would
  replace them. `flock` does this on Linux; macOS does not come with it.
  Cap the cache with `SCCACHE_CACHE_SIZE`.
- **Or a read-only warm seed.** Without sccache, build the base ref once
  into a seed directory with the same toolchain and environment, leave it
  read-only, and start each ref's target dir as a copy: `cp -a
  --reflink=auto ~/ci-seed/target "$work/target"` (a reflink is free on
  btrfs and XFS; elsewhere it is a full copy). Cargo reuses the
  dependencies from it; the workspace crates are rebuilt anyway, since the
  checkout's path differs. Refresh the seed when `Cargo.lock` or the
  toolchain changes. Never build into the seed itself.
- **The quick e2e set.** `cargo test --workspace` includes `leep-e2e`, so
  exclude it and name the quick suites: `e2e`, `events`, `admission`,
  `ready`, `reload`, `verify` and `mirror` take about 70 seconds together
  once built (`cargo build --workspace` first: they run the binaries). With
  `LEEP_E2E_BIN_DIR` set, which saves the test harness's own workspace
  build, build the five binaries the tests run into that directory first:
  `cargo build -p leep-cli -p leep-server -p leep-git -p leep-mcp -p
  leep-soak` (`leep`, `leep-server`, `leep-git`, `leep-mcp`, `leep-soak`).
  The harness checks for all five at its first use and names every one
  missing, with that command. Pass `--no-fail-fast` when naming several
  suites, or cargo stops at the first that fails. The
  SIGKILL crash test (`--test crash`, "Crash and fault tests" below) runs
  its rounds several times over, and takes 20 minutes or more on a small
  shared box: run it only for refs that touch `land`, GC, a store backend
  or the ref log, one at a time. Its harness builds the workspace's test
  binaries itself (`cargo test --workspace --no-run`), on top of whatever
  the other checks left in the target dir; on an 8 GB box with 22 GB of
  disk that once failed every round, the linker killed by `SIGBUS`. Run it
  from a cleared target dir, so it does not stack on the other builds:
  `rm -rf "$CARGO_TARGET_DIR/debug"`, then `cargo build --workspace` and
  `cargo test -p leep-e2e --test crash`. The other `leep-e2e` suites (backup,
  repack, compaction, indexing, migration, soak smoke) belong to the change
  that touches their area.
- **Test executables in batches.** `cargo test` links every test
  executable it selects before it runs the first one, and each
  integration test file is an executable of its own that carries the
  whole crate and its dependencies. With the settings above
  (`CARGO_INCREMENTAL=0`, no debug info), leep-server's are about 90 MB
  each and it has 68 test files, so `cargo test -p leep-server` needs
  about 6 GB at once on top of the build; leep-cli has 89 test files,
  and `cargo test --workspace` needs every crate's together. On a box
  with a few GB free, `-j1` does not help (it lowers memory, not the disk
  total). There, replace the line `cargo test --workspace --exclude
  leep-e2e &&` of the recipe above with

  ```sh
  cargo test --workspace --exclude leep-e2e --exclude leep-server --exclude leep-cli &&
    scripts/test-batches.sh --units leep-server &&
    scripts/test-batches.sh --units leep-cli &&
  ```

  and the `cargo test -p leep-e2e --test ...` line with
  `scripts/test-batches.sh leep-e2e e2e events admission ready reload
  verify mirror`. `scripts/test-batches.sh` runs a package's test files
  six at a time (`--size N`), all of them when none are named, and
  deletes each batch's test executables before the next; `--units` first
  runs the unit and doc tests, as `cargo test -p` would. It takes the
  executables from cargo's own build messages and deletes only those
  under the target dir's `deps`, so the `leep` and `leep-server` binaries
  the e2e tests run stay. Nothing else may build or run in the same
  target dir meanwhile. For leep-e2e it builds the workspace once and
  sets `LEEP_E2E_BIN_DIR`, since without it the harness runs `cargo test
  --workspace --no-run` itself and links every test executable again. A
  batch that does not build counts as failed and the next one runs; a
  test name the package does not have is an error. A batch of six
  leep-server files peaks at about 550 MB.
- **A full disk is not a failed test.** Treat `os error 28` and the LLVM
  IO failure as an infrastructure error: free space and rerun, and post
  nothing for that changeset rather than `fail`.
- **Post for the id.** `leep checks post "$head" test pass|fail` with the
  id you checked out, never the ref name, which may have moved meanwhile
  (see "Setting up CI" above). Only a token whose `checks` names the check
  may post; agent tokens normally cannot.
- **Leep's object cache.** Every checkout shares one object cache
  (`~/.cache/leep/objects`), which grows with every file version fetched.
  `leep cache prune` at the end removes what no remaining working copy
  needs and has not been used for 14 days; `--max-size 10G` also caps it,
  least recently used first. A throwaway sandbox can instead set
  `LEEP_CACHE_DIR` inside `$work` and lose it with the rest.

## Git mirror

`leep-git mirror run` keeps a git remote (GitHub, GitLab, any server git
can push to over https, ssh or a path) in step with a Leep server
([ADR 0046](adr/0046-live-git-mirror.md)). Lands reach the remote within
about a second plus the push time. With `--import`, commits pushed to the
remote land in Leep when they fast-forward the Leep ref. When both sides
moved, the mirror reports `diverged` and stops that ref until someone merges
in git; with `--on-divergence merge` it first tries a clean merge on the
server and lands it. With `--land-branches`, people push to
`leep-land/<ref>/<name>` and the mirror lands that work through Leep like an
agent's land ([ADR 0049](adr/0049-mirror-merges-and-land-branches.md)). With
`--ref-prefix review/`, every Leep ref under `review/` is pushed to the
branch of the same name as it appears, and its branch is deleted when the
Leep ref is ([ADR 0061](adr/0061-mirror-ref-prefixes.md)); with `--import`
as well, a person's commits on such a branch are imported and landed on the
Leep ref. With `--primary git` (or `@git` on one `--ref`), the remote is
that ref's source of truth: when both sides moved, Leep's unpushed lands are
replayed onto the remote's commits and the remote only fast-forwards, and a
Leep undo is moved forward again ([ADR 0062](adr/0062-git-primary-refs.md)).
It never resolves a conflict itself. The only branches it force-pushes are
those of prefix refs, and only with a lease on a tip the Leep ref held or
the mirror imported.

The mirror is a separate process. It talks to `leep-server` over the HTTP
API with a token, and to the remote with the system `git` (2.30 or later).
It needs no access to the metadata or blob stores. Run one mirror per remote.

```sh
LEEP_TOKEN=$(cat /etc/leep/mirror.token) \
leep-git mirror run \
  --server https://leep.internal:8080 \
  --remote https://github.com/acme/app.git \
  --work-dir /var/lib/leep-mirror/app \
  --ref main --ref release/1.0 --tags \
  --import --on-divergence merge --land-branches \
  --listen 127.0.0.1:9188
```

- **Token.** Pass it with `--token-file` or `LEEP_TOKEN`, never on the
  command line. A `read` token is enough without `--import`. With
  `--import` the mirror creates changesets and moves refs, so it needs a
  `write` token. Its name is the actor of the mirror's ref log entries
  (operation `git-mirror`), so give it a recognisable name such as
  `git-mirror`.
- **Git credentials** stay with git:
  - for https, a credential helper or a token in the helper's store. A
    token embedded in the URL also works, and the mirror redacts it from
    every log line and the status file, but a helper keeps it out of the
    process list;
  - for ssh, a deploy key with write access, for example through
    `GIT_SSH_COMMAND="ssh -i /etc/leep/deploy_key -o IdentitiesOnly=yes"`.

  The mirror sets `GIT_TERMINAL_PROMPT=0`, so a missing credential fails
  with an error rather than waiting for a password.
- **Work directory.** Holds `git/` (a bare repository of everything
  exported and fetched), `map` (changeset to commit), `status.json` and a
  lock that stops a second mirror on the same directory. Keep it on
  persistent storage and back it up.
  - If you lose it, a new mirror rebuilds it by exporting again; exports
    are deterministic, so the commits come out the same. The exception is a
    commit imported from git that Leep cannot reproduce, such as one with
    submodules: that ref then reports `diverged` instead of pushing
    anything wrong.
- **Branch protection.** The remote must let the mirror's credential push
  to the mirrored branches, and create and delete branches under
  `--diverged-prefix` (default `leep-diverged/`) and, with
  `--land-branches`, delete branches under `--land-prefix` (default
  `leep-land/`). People need to be able to push there. The mirror never
  needs force-push rights: it deletes a land branch with a lease on the
  value it landed.
  - With `--ref-prefix`, it must also create, update with a lease and
    delete branches under each prefix. Nobody else should push there.
  - An exception is a ref listed in `--allow-rewind`, which it updates with
    `--force-with-lease`. `main` and tags cannot be listed there.
  - Required pull requests or status checks on the mirrored branch make
    every push fail. The ref goes to `error` after three rejections. Let the
    mirror's account bypass those rules.

| Flag | Default | Meaning |
|---|---|---|
| `--ref NAME[:GIT_REF][@git\|@leep]` | – | Mirror a Leep ref, repeatable. `NAME` maps to `refs/heads/NAME`, `tags/T` to `refs/tags/T`. `@git` or `@leep` names the ref's source of truth; without it, `--primary` decides. |
| `--primary` | `leep` | Which side wins a race on a `--ref` that does not say. `leep`: ADR 0046's rules (both moved: `diverged`; an undo: `rewound`). `git`: the remote's commits are imported and Leep's unpushed lands replayed onto them by `POST /v1/refs/{name}/rebase-onto`; an undo is `restored` to the remote's tip. Needs `--import`. Tags are never git-primary, and a git-primary ref cannot be in `--allow-rewind` or under the server's `--protect-ref`. |
| `--tags` | off | Also mirror every Leep tag. Tags are created, never moved. |
| `--ref-prefix PREFIX` | – | Also mirror every Leep ref under `PREFIX` (such as `review/`) to the branch of the same name, as refs appear and go. Repeatable. Push-only without `--import`, two-way with it; see "Prefix refs" below. Must end in `/` and not overlap `--diverged-prefix`, `--land-prefix`, another prefix or any `--ref`. |
| `--import` | off | Land fast-forward pushes from the remote in Leep, through the land policy. Also makes prefix refs two-way. |
| `--interval` | `1s` | How often to check the ref log for moves. |
| `--git-poll` | `15s` | How often to `ls-remote` the remote. `POST /poke` polls at once. |
| `--reconcile` | `60s` | Re-read every Leep ref even if the ref log is quiet. |
| `--git-timeout` | `10m` | Kill a git command that runs longer. |
| `--max-backoff` | `5m` | Longest wait between retries of a failing ref. Refusals while Leep keeps moving count one failure per backoff step, so new lands do not lengthen the wait; each land is still tried at once. |
| `--allow-rewind NAME` | – | Push Leep undos of this ref with a lease. Never `main` or a tag. |
| `--diverged-prefix` | `leep-diverged/` | The branch prefix the mirror owns. |
| `--on-divergence` | `report` | When both sides moved: `report` stops the ref for a merge in git; `merge` (needs `--import`) asks the server for a merge and lands it when it is clean and the land policy allows, and reports otherwise. |
| `--merge-author` | `Leep git mirror <git-mirror@leep.invalid>` | Author of the mirror's merges. Part of each merge's id: choose once. |
| `--land-branches` | off | Land remote branches `PREFIX<ref>/<name>` onto the Leep ref `<ref>` through the server's land, then delete them. Needs `--import`. |
| `--land-prefix` | `leep-land/` | Prefix of land branches. Must not overlap `--diverged-prefix` or any mirrored branch. |
| `--github-reviews` | off | Bring pull request reviews on the branches of two-way prefix refs into Leep as reviews for the mapped principal ([ADR 0063](adr/0063-github-reviews.md)); see "GitHub reviews" below. Needs `--import`, a `--ref-prefix`, `--github-users` and a Leep token with `"review_for": true`. |
| `--github-users FILE` | – | `login = principal` lines: which GitHub logins count as which Leep reviewers. Only mapped logins count. |
| `--github-api-token-file FILE` | – | A GitHub token with read access to pull requests (`LEEP_GITHUB_TOKEN` also works). Not the deploy key. |
| `--github-pulls` | off | Open, update and close a pull request for each prefix ref; see "GitHub pull requests and checks" below. |
| `--github-pull-base BRANCH` | `main` | The branch those pull requests go into. |
| `--github-checks` | off | Post GitHub check runs and commit statuses as Leep checks; see below. |
| `--github-check-prefix` | `github.` | Start of those checks' names in Leep. |
| `--github-calls-per-hour N` | `3000` | The most requests to GitHub in any hour, for all `--github-*` flags together. |
| `--github-repo OWNER/REPO` | from `--remote` | The repository on GitHub, when the remote URL does not say. |
| `--github-api-url` | `https://api.github.com` | A GitHub Enterprise server's API root. |
| `--provenance-trailers`, `--no-changeset-trailer` | off | Change commit messages, and so commit ids. Choose once, before the first push: the first start records them as the store's git commit style (ADR 0090), and a mirror started later with other flags refuses to start. |
| `--listen ADDR` | off | Serve `GET /metrics`, `GET /status`, `GET /health` and `POST /poke`. |
| `--once` | off | Run until nothing changes, then exit 0 if healthy and 1 if not (for cron or a check). Waits at most 60 seconds for a server it cannot reach at start (a last try at the 60th second), then exits 1 saying so. |

**First start against an existing remote.** If the remote is the repository
Leep was first imported from (`leep-git import`), the mirror's first run
exports Leep's history over HTTP. Imported changesets reproduce their
original commits, so the first push is a fast-forward. If the remote was
filled by `leep-git export`, add `--no-changeset-trailer` to produce the
same commits. Without it, the ref reports `diverged` on the first run.

**The store's git commit style** (ADR 0090). The server derives git ids
for its objects (`git-commit-v1` and its kin) under one commit style per
store, kept at `GET /v1/git/style`. The first mirror start records its
flags there; so does the first derivation of a commit id, with the
mirror's defaults. A store that already runs a mirror with
`--provenance-trailers` or `--no-changeset-trailer` should have that style
recorded before anything else derives git ids:
`curl -X POST -H 'Content-Type: application/json' -H "Authorization: Bearer $TOKEN" \
-d '{"style":"plain"}' $SERVER/v1/git/style` (`plain` for
`--no-changeset-trailer`, `trailer` otherwise, `+provenance` appended for
`--provenance-trailers`). Restarting the mirror records the same thing.

A style recorded by mistake can be undone: `leep-server repair drop --kind
git-style-v1` removes it together with every git id derived under it
(`git-commit-v1`, `git-tree-v1`, `git-blob-v1`, `git-oid-v1`), so no id
survives under another style. Restart the servers afterwards (each keeps
the style it read), then start the mirror with the flags you want, which
records them. A remote the mirror already pushed to under the old style
holds those commits; changesets exported again under a new style get new
commit ids there, so do this before a mirror's first push, or expect its
refs to report `diverged`.

**Webhooks.** To skip the `--git-poll` delay, point a push webhook from
GitHub or GitLab at `POST http://<mirror>/poke`, through a proxy that
only forwards that path. The poke carries no data and needs no secret:
at worst a forged one makes the mirror poll sooner. A poke also tries a
ref in `error` or backing off, or waiting for a lock file, again at
once, so after fixing a hook or branch protection, `curl -X POST
http://<mirror>/poke` instead of waiting out `--max-backoff`; a refusal
again counts no new failure.

**A server that is away at start.** The mirror's first request to the
server agrees the commit style. It waits, and tries again, while the server
cannot be reached: the connection is refused or drops, the host name does
not resolve, TLS fails, or the server answers 502, 503 or 504 (starting,
restarting, its database away). A mistyped `--server` host name or a TLS
setting that never works therefore waits for ever too, since a name may
simply not resolve yet at boot: the log line and `waiting` name the server
address and say to check `--server`. The pause between tries doubles from
1 second to at most 15 seconds (or `--max-backoff`, if shorter), and `POST
/poke` ends a pause. Each try that fails logs `cannot reach the server at
<address> yet`. Meanwhile `GET /health` answers `ok` (the process is
alive), and `status.json`, `GET /status` and `mirror status` show `waiting`
with the address, the first failure's time and the last error; `mirror
status` exits 1. Any answer from the server itself exits at once with its
message and clears `waiting`: a refused token (401, 403), an unknown
repository (404), a style that does not match, a 500.

**What a push failure means.** A push the remote refuses (a hook, branch
protection) is `the remote rejected the push` and is retried with
backoff. A remote that could not lock the ref because a `.lock` file is
left there is `the remote could not update`, counts no failure and is
tried again every `--git-poll`, or at once on `POST /poke`; its log line
is written once while it lasts. The same holds for a diverged branch and
a land branch the mirror pushes or deletes. git's words for a lock
depend on its version on the remote. The remote's `cannot lock ref
'<ref>': Unable to create '...lock': File exists.` line marks a lock
whenever git sends it (2.39 and 2.56 do). Some versions (2.52, for one)
send only the status `reference already exists`, which the mirror takes
as a lock for a ref it read as existing; for a new ref the same words
also mean another push created it first, so there it stays a refusal,
retried with backoff. A ref that moved or appeared on the remote during
the push is a race, and stays a refusal: git 2.39 gives it the same
status as a lock (`failed to update ref`) and only the remote's line
tells them apart; 2.52 and 2.56 say `incorrect old value provided` or
`reference already exists`. After a push that failed without an answer,
the mirror reads the remote ref: if it holds exactly the pushed commit
the push is counted done, logged as `the answer was lost; the remote has
it`; otherwise it is an `error` as before.

### Mirror states

`leep-git mirror status --work-dir DIR` prints each ref's state, both
values, the lag and the reason. `--json` prints the whole status document,
which `GET /status` also serves. The command exits 0 when every ref is
`in-sync` or `pending`, 1 when a ref needs a person or the status is more
than three intervals old (the daemon is down or stuck in a long push), and 2
when there is no status file.

| State | Meaning | What to do |
|---|---|---|
| `in-sync` | The remote ref is the export of the Leep ref. | Nothing. |
| `pending` | One side moved and the mirror is catching up, or retrying after the remote moved under a push. | Nothing, unless the lag keeps growing ([LeepMirrorLagging](RUNBOOKS.md#leepmirrorlagging)). |
| `diverged` | Both sides have commits the other lacks. Leep's side is on `leep-diverged/<branch>`. With `--on-divergence merge` the detail says why the mirror did not merge: the conflicting paths, a file too costly for the server to merge (ADR 0122), a land policy refusal, or a remote tip Leep moved back from. On a git-primary ref the detail says why Leep's lands were not replayed: the conflicting paths, or the server's refusal. For a two-way prefix ref: a person's commits on the branch conflict with an agent's rewrite of the ref. | With `--import`: in git, merge `origin/leep-diverged/<branch>` into the branch and push. The mirror lands the merge and deletes the diverged branch. Without `--import` a merge pushed in git is never landed: see "A hand push on a push-only ref" below. For a prefix ref, one side takes the other's changes: the person rebases and pushes, or the agent lands them and the person resets the branch. |
| `rewound` | Leep moved the ref back (an undo). The remote keeps the newer commits. | Land a revert in Leep (the usual fix), or, for a scratch branch, allow it with `--allow-rewind`. A git-primary ref is `restored` instead. |
| `restored` | A git-primary ref Leep moved back was moved forward again to the remote's tip. Clears on the next cycle. | Nothing. To move such a ref back, revert on the remote. |
| `remote-ahead` | The remote has commits Leep lacks and `--import` is off. For a prefix ref without `--import`: someone pushed to its branch, before or after the Leep ref was deleted. | Enable `--import`, which lands them; or land the work in Leep and follow "A hand push on a push-only ref" below; or, if nobody wants them, remove the commits from the remote. For a prefix ref, land the work in Leep, then delete the branch, or turn on `--import` so such pushes are imported. |
| `refused` | Leep's land policy refused a push from git (unsigned, unreviewed, OWNERS), or refused a git-primary replay (a ref under `--protect-ref`). The detail quotes the server. | Approve the changesets with `leep review`, or revert the push in git. For a protected git-primary ref, protect the branch on the remote and drop `--protect-ref` for it. Checked again every minute. |
| `deleted-in-leep` | The Leep ref of a `--ref` is gone. The remote branch is left alone. (A prefix ref's branch is deleted instead.) | Delete the remote branch by hand if that is intended. |
| `deleted-on-remote` | The branch of a two-way prefix ref was deleted on the remote while its work is landed on no mirrored `--ref`. The Leep ref is kept and the branch is not pushed again until the ref moves. (Had the work been landed, the Leep ref would have been deleted too.) | Land the work, after which the mirror deletes the ref, or delete the ref in Leep. |
| `error` | The last attempt failed: server, remote, credentials, or the remote rejecting pushes. Retried with backoff; a remote that could not update the ref (a lock file) is tried again every `--git-poll`. `POST /poke` tries again at once. | Read the detail and the log ([LeepMirrorLagging](RUNBOOKS.md#leepmirrorlagging)). |

**A hand push on a push-only ref.** Without `--import` the mirror lands
nothing pushed to git, so after someone pushes to a mirrored branch by
hand, merging in git does not help: the merge stays unlanded and the ref
diverges again at the next land. Either run the mirror with `--import`, or
put the remote back to Leep's side once the work is in Leep. The ref's
detail gives these steps with the exact commit ids:

1. Land the work that was pushed in Leep (a Leep user applies it and
   lands it as any change). The ref then reports `diverged`, and the mirror
   pushes Leep's side to `leep-diverged/<branch>`.
2. Check that Leep's side holds that work: `git fetch origin`, then
   `git merge-tree --write-tree origin/leep-diverged/<branch> <remote tip>`
   must print the same tree as
   `git rev-parse origin/leep-diverged/<branch>^{tree}`. A different tree
   means something pushed is not in Leep yet (or the mirror has not pushed
   the land yet).
3. An operator overwrites the branch with Leep's side, with a lease on the
   exact tip:
   `git push --force-with-lease=refs/heads/<branch>:<remote tip> origin
   origin/leep-diverged/<branch>:refs/heads/<branch>`. This drops
   everything on the branch that is not in Leep. If someone pushed again
   meanwhile, the lease refuses; look again from step 1. The mirror then
   reports `in-sync` and deletes the diverged branch.

The mirror never does that push itself.

### Mirror metrics

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `leep_mirror_up` | gauge | none | 1 while the mirror serves metrics. |
| `leep_mirror_ref_state` | gauge | `ref`, `state` | 1 for the state each ref is in, 0 for the others. |
| `leep_mirror_lag_seconds` | gauge | `ref` | Seconds since the two sides first differed; 0 in sync. |
| `leep_mirror_last_sync_timestamp_seconds` | gauge | `ref` | When the ref was last in sync. |
| `leep_mirror_pushes_total` | counter | `ref`, `result` = `ok`, `rejected`, `failed` | Pushes of mirrored refs. `rejected` is the remote refusing (it moved, or branch protection); `failed` is a transport or credential failure. |
| `leep_mirror_imports_total` | counter | `ref`, `result` = `landed`, `refused`, `lost_race` | Remote pushes the mirror tried to land in Leep. |
| `leep_mirror_divergences_total` | counter | `ref` | Times the ref entered `diverged`. A steady rate means people push to a ref agents land on all the time. With `--on-divergence merge` only divergences the mirror could not merge count. |
| `leep_mirror_merges_total` | counter | `ref`, `result` = `landed`, `conflicts`, `refused`, `lost_race` | The mirror's automatic merges (`--on-divergence merge`). `conflicts` and `refused` fall back to `diverged`. |
| `leep_mirror_replays_total` | counter | `ref`, `result` = `ok`, `conflicts`, `refused`, `stale_base` | Replays of a git-primary ref's unpushed lands onto the remote's commits. `conflicts` and `refused` fall back to `diverged`; `stale_base` means a side moved during the import and the pair was read again. |
| `leep_mirror_restores_total` | counter | `ref` | Times a git-primary ref Leep moved back was moved forward again to the remote's tip. |
| `leep_mirror_refs_deleted_total` | counter | none | Two-way prefix refs deleted in Leep after their branch was deleted on the remote with the work landed. |
| `leep_mirror_github_reviews_total` | counter | `ref`, `result` = `approved`, `rejected`, `withdrawn`, `unmapped` | Reviews posted to Leep from the ref's pull request (`--github-reviews`); `unmapped` counts reviews by logins `--github-users` does not map, per poll. |
| `leep_mirror_github_pulls_total` | counter | `ref`, `result` = `opened`, `updated`, `closed` | Pull requests changed by `--github-pulls`. |
| `leep_mirror_github_checks_total` | counter | `ref`, `result` = `passed`, `failed`, `refused` | GitHub results posted as Leep checks (`--github-checks`); `refused` are names the mirror token's `checks` grant does not list. |
| `leep_mirror_land_branches_total` | counter | `ref`, `result` = `landed`, `conflicts`, `refused` | Land branches tried, counted once per pushed commit. |
| `leep_mirror_land_branches_failing` | gauge | `ref` | Land branches left on the remote because they conflict or were refused (`ref=""` for a name that matches no mirrored ref). |
| `leep_mirror_branches_deleted_total` | counter | none | Branches under a `--ref-prefix` deleted because their Leep ref was deleted. |
| `leep_mirror_commits_exported_total` | counter | none | Commits written from changesets. |
| `leep_mirror_commits_imported_total` | counter | none | Changesets created from remote commits. |
| `leep_mirror_errors_total` | counter | `stage` = `leep`, `git`, `export`, `import`, `github` | Failed steps. |
| `leep_mirror_cycles_total` | counter | none | Poll cycles. |
| `leep_mirror_last_cycle_timestamp_seconds` | gauge | none | When the last cycle finished. |

Counters restart from 0 when the mirror restarts. The log goes to stderr,
one line per state change, push or landed import, with credentials
redacted.

### Prefix refs

With `--ref-prefix review/`, the mirror follows Leep refs under `review/`
without a `--ref` for each. Agents land on `review/<area>-<desc>` and the
branch of that name appears on the remote, ready for a pull request.

- **Found as they appear.** Each read of Leep's refs adds new ones; the
  status lists them with `"ref_prefix": "review/"`.
- **Push-only without `--import`.** A push to the branch is reported as
  `remote-ahead` (or `diverged` if Leep moved too) and left there. Prefix
  refs are never merged (`--on-divergence`) or landed onto by a land branch
  either way.
- **Two-way with `--import`** ([ADR 0062](adr/0062-git-primary-refs.md)).
  A person's commits on top of the branch are imported and the Leep ref
  moves forward to them, through the ref's land policy. When an agent
  rebased or squashed the ref as well, the person's commits are imported and
  landed onto the new ref with `POST /v1/land` (the server replays them,
  as it does a land branch), and the branch is pushed with a lease on the
  exact tip imported, so the person's commits get new ids there, as a
  rebase of a pull request gives them. A conflict is reported as
  `diverged` and nothing moves. A branch deleted on the remote deletes the
  Leep ref too when the ref's tip, or a rebased copy of it, is in a
  mirrored `--ref`'s history (a merged pull request); a landed changeset
  there that names the ref's tip in `leep.rebased_from` counts as its
  landing, also when it was resolved by hand (`leep commit` after a
  conflicted `leep land`, `leep_resolve_and_land`). Otherwise the ref is
  kept and reported as `deleted-on-remote`, and the branch is not pushed
  again until the ref moves. A branch deleted while the mirror was down
  is pushed again on its next start: the mirror cannot tell that from a
  branch it never pushed, and never drops work to guess.
- **Rewrites.** When an agent rebases or squashes its review ref, the mirror
  pushes the new value with `--force-with-lease` on the old one, but only
  if the Leep ref held the remote's tip (checked in the ref log). Otherwise
  it reports, or with `--import` imports, as above.
- **Deletes.** When the Leep ref is deleted, the mirror deletes the branch
  with a lease on that same tip, under the same check, and stops tracking
  it. This is healthy: the deletion is listed under `deleted_branches` in
  the status and counted in `leep_mirror_branches_deleted_total`. A branch
  deleted in Leep while the mirror was down is deleted on its next start.
  If the remote refuses the lease, or the branch holds commits the Leep ref
  never held, nothing is deleted and the ref reports `remote-ahead`.

The mirror never deletes or rewinds a branch outside its prefixes, a tag,
or a `--ref` branch such as `main`.

### GitHub reviews

With `--github-reviews` ([ADR 0063](adr/0063-github-reviews.md)), a team
reviews once, on GitHub, and Leep's review gate (`--require-review`,
`OWNERS`; [ADR 0011](adr/0011-review-service.md)) holds. After each remote
poll, for every two-way prefix ref whose branch has an open pull request,
the mirror reads the pull request's reviews, keeps the latest per login,
and posts the matching Leep review for the mapped principal on every
changeset of the ref that is not yet on the pull request's base ref:

| latest GitHub review by a mapped login | Leep review posted |
|---|---|
| `APPROVED` on the pull request's current head | `approve` |
| `CHANGES_REQUESTED` | `reject` |
| `APPROVED` on an older head, `DISMISSED`, or gone where one was posted | `withdrawn` |

- **The mapping file is the trust root.** `--github-users` lists
  `login = principal`; a review by any other login is counted
  (`leep_mirror_github_reviews_total{result="unmapped"}`) and ignored. A
  login and a principal may each appear once.
- **The Leep token needs `"review_for": true`** in the tokens file (see
  [DEPLOY.md](DEPLOY.md)). Such a token writes reviews as anyone it
  names, so give it to the mirror and nothing else. Every review it posts
  carries a `source` of the form `github:OWNER/REPO#N/reviews/ID`, which
  `leep reviews` shows and which the mirror uses to tell its own reviews
  from a person's: a review someone posted in Leep directly is never
  changed by the mirror.
- **The GitHub token** needs read access to pull requests
  (`pull_requests: read` for a fine-grained token). Pass it with
  `--github-api-token-file` or `LEEP_GITHUB_TOKEN`, never on the command
  line. The mirror's git credential is not reused.
- **Nothing lands because of this.** The agent, or `leep land`, still
  lands when `leep review status` says approved. Stale approvals (of an
  older head) are withdrawn whether or not the repository dismisses stale
  reviews itself, since Leep ties an approval to one changeset id.
- **Crashes and outages.** The mirror keeps no record of what it posted:
  it reads Leep's reviews and posts only the differences, so a failure
  anywhere, GitHub's or its own, is made good by the next poll. GitHub
  failures are counted in `leep_mirror_errors_total{stage="github"}` and
  logged; they never change a ref's state.
- A pull request whose base is not a mirrored `--ref` is logged and
  skipped: the mirror cannot tell which changesets it covers.

### GitHub pull requests and checks

[ADR 0114](adr/0114-github-native-sync.md). Two flags, both off by default,
make the mirror do the GitHub side of the review flow, so nobody runs `gh`:

```sh
leep-git mirror run --server "$LEEP" --token-file mirror.token \
  --remote https://github.com/acme/app.git --ref main \
  --ref-prefix review/ \
  --github-pulls --github-checks \
  --github-api-token-file gh.token
```

**`--github-pulls`.** For every prefix ref whose branch holds Leep's head,
the mirror opens a pull request into `--github-pull-base` (default `main`).
The title is the oldest unlanded changeset's subject; the body is the rest
of its message and the ref's changesets, ending in the marker
`<!-- leep-mirror ref=review/... -->`. Both follow the ref as it moves. Once
the ref's head (or a rebased copy) is on a configured `--ref`, or the ref is
deleted in Leep, the pull request is closed with a comment saying which.

- Only pull requests with the marker are touched. If a person opened one
  for the branch first, it stays theirs.
- A pull request a person closes stays closed until the ref moves.
- The GitHub token needs `pull_requests: write`.

**`--github-checks`.** For every mirrored ref whose remote commit is Leep's
head, the mirror reads the commit's check runs and commit statuses and posts
each finished one as a Leep check on that changeset: `pass` for `success`
and `neutral`; `fail` for `failure`, `timed_out`, `action_required`,
`startup_failure` and `error`. A commit often has several runs of one check
(main's push, a review ref made at it, a pull request, a re-run): the newest
run whose job ran, or is still running, decides. A `skipped` or `cancelled`
run never replaces it. With no such run, `cancelled` is `fail`, and
`skipped` alone is no result at all. So a check whose job a condition skips
on a ref's push (such as `docker` and `perf` on review refs) reaches Leep
for a commit only once a run of that job exists for it, such as an open
pull request's: until then a policy that requires it on that ref waits.
When a commit status has the same name as a check whose runs were all
skipped, the status decides. A result is put right while the changeset is
still a mirrored ref's head (the mirror looks again after a restart, and up
to hourly once finished), but a pass already posted for skipped runs alone
is not taken back, as there is nothing to post instead; `green/<ref>` never
moves back. The Leep name is
`--github-check-prefix` (default `github.`) plus the GitHub name in lower
case with anything outside `a-z 0-9 - _ .` as `-`: `Unit tests` becomes
`github.unit-tests`.

- **Checks never hold back a land** ([ADR
  0091](adr/0091-known-good-refs-and-check-attestations.md)). `leep checks`
  shows them, and a known-good ref moves on those its policy names.
- The mirror's Leep token needs each name in its `checks` grant, for example
  `"checks": ["github.unit-tests", "github.lint"]`. A refused result is
  counted, logged with the server's reason and tried again no sooner than
  ten minutes later.
- No token may post a check on a changeset it created, so commits the mirror
  itself imported from git (`--import`) show no GitHub checks in Leep.
- The GitHub token needs `checks: read` and `statuses: read`.
- GitHub names that map to one Leep name (`Lint` and `lint`) count as one
  check, which passes only when all of them did. This is logged once.

**How much GitHub is asked.** Checks are read 30 s after a push, then less
and less often: up to every 15 minutes while some are unfinished, up to
every hour once all are finished. A pull request is looked at when its ref
moves or lands, and hourly. So a result can arrive up to 15 minutes late, and
one run again on GitHub up to an hour late. `--github-calls-per-hour`
(default 3000; GitHub allows 5000 per token) caps all requests, those of
`--github-reviews` included. At the cap the mirror logs it once and waits.
`--github-reviews` still asks about every ref at every poll.

### Land branches

With `--land-branches`, a person hands work to Leep by pushing it to
`leep-land/<ref>/<name>` instead of to `<ref>`:

```sh
git push origin HEAD:leep-land/main/fix-login
```

The mirror imports the commits and lands them with `POST /v1/land`: a
fast-forward if the branch sits on the current head, otherwise the server
rebases them onto it like an agent's land. Then it deletes the branch and
pushes the new head to `main`. `<ref>` is the longest mirrored branch the
name continues, so `leep-land/release/1.0/x` lands on `release/1.0` when
that is mirrored.

A land branch that cannot land stays on the remote and is listed under
`land_branches` in the status (`leep-git mirror status` prints it as
`land branch ... conflict` or `refused`):

| State | Meaning | What to do |
|---|---|---|
| `pending` | Seen and not landed yet. | Nothing. |
| `conflict` | It conflicts with the ref; the detail lists the paths. Checked again every 30 seconds. | Rebase it onto `origin/<branch>`, resolve, and push it again (with `--force-with-lease`; it is your branch). |
| `refused` | The land policy refused it, it contains a merge commit (land replays only linear stacks), the ref does not exist, or its name matches no mirrored ref. Checked again every minute. | Read the detail: get a review or signature, rebase away the merge, or fix the name. |
| `error` | The last attempt failed (server or remote). Retried with backoff. | As for the ref's `error` state. |

A failing land branch does not make `mirror status` exit 1: it needs the
person who pushed it, not the operator.
[LeepMirrorLandBranchFailing](RUNBOOKS.md#leepmirrorlandbranchfailing)
opens a ticket after an hour.

**Crashes.** Killing the mirror at any moment is safe, SIGKILL included.
Each cycle decides from the current Leep ref and remote ref, not from
remembered progress. A push the remote accepted before the crash is found
there, and a push is never repeated. An import that created changesets but
did not move the ref finishes on restart, without importing anything twice.
A merge the mirror made but did not land is made again with the same id,
because its author, message and time depend only on the two sides. A land
branch landed but not deleted is landed again, which the server answers
with what is already there, and then deleted.
`LEEP_MIRROR_CRASH_AT` is a test hook that aborts the process at a named
step; never set it in production.

## Dogfooding: Leep on Leep

Leep's own development runs through a live Leep server. Leep ref
`main` is the source of truth, and GitHub `main` is its mirror. Agents land
work on Leep refs `review/<area>-<desc>`; the mirror pushes each one to the
GitHub branch of the same name. When the checks pass the agent reports to the
coordinator, who has the diff reviewed; on the coordinator's "land it" the
agent squashes and lands it on `main`, and the mirror pushes that to GitHub
`main` as a fast-forward. Nothing is merged on GitHub, and a pull request there
is optional. The review, and what stays with the maintainer, are in
[REVIEWING.md](REVIEWING.md). Both trunks are called `main`: in this section
`main` is the Leep ref unless it says GitHub. (Older records, such as ADRs 0061
to 0063, call the Leep ref `leep-main`.)

### Server and mirror

Run `leep-server` with `--protect-ref main` (or
`LEEP_PROTECT_REFS=main`), so `main` only moves forward and cannot
be deleted. Give the mirror its own write token named `git-mirror`.

The mirror runs from the same image, as its own container:

```sh
docker run -d --name leep-mirror --restart unless-stopped \
  --entrypoint leep-git \
  -v leep-mirror:/var/lib/leep-mirror \
  -v /etc/leep/mirror/deploy_key:/run/secrets/deploy_key:ro \
  -v /etc/leep/mirror/known_hosts:/run/secrets/known_hosts:ro \
  -v /etc/leep/mirror/token:/run/secrets/leep_token:ro \
  -e GIT_SSH_COMMAND="ssh -i /run/secrets/deploy_key -o IdentitiesOnly=yes \
      -o UserKnownHostsFile=/run/secrets/known_hosts -o StrictHostKeyChecking=yes" \
  -p 127.0.0.1:9188:9188 \
  leep:dev mirror run \
  --server http://leep-server:7070 \
  --token-file /run/secrets/leep_token \
  --remote git@github.com:OWNER/leep.git \
  --work-dir /var/lib/leep-mirror/leep \
  --ref main:refs/heads/main --import --on-divergence report \
  --land-branches --ref-prefix review/ \
  --listen 0.0.0.0:9188
```

- `--ref main:refs/heads/main --import` mirrors `main` both ways,
  so a break-glass push to GitHub `main` comes back into Leep (below).
- `--on-divergence report`: the mirror never merges the two by itself.
- `--land-branches`: people and bots hand work to Leep through
  `leep-land/main/<name>`.
- `--ref-prefix review/`: every review ref appears on GitHub, and goes away
  when the Leep ref is deleted ([Prefix refs](#prefix-refs)).

**The deploy key.** Generate an ed25519 key for this purpose alone and add
it to the GitHub repository as a deploy key with write access. On the VPS:

```sh
install -d -o root -g root -m 0700 /etc/leep/mirror
ssh-keygen -t ed25519 -N '' -C leep-mirror -f /etc/leep/mirror/deploy_key
ssh-keyscan -t ed25519 github.com > /etc/leep/mirror/known_hosts  # check against GitHub's published fingerprint
# The image runs as uid 10001. The 0700 root directory keeps every host
# user but root away from the key.
chown 10001:10001 /etc/leep/mirror/deploy_key /etc/leep/mirror/token
chmod 0400 /etc/leep/mirror/deploy_key /etc/leep/mirror/token
rm /etc/leep/mirror/deploy_key.pub
```

Mount it into the mirror container and nowhere else: not into
`leep-server`, not into agent containers, and not into CI. Agents never
need git credentials: they land in Leep and the mirror pushes.

### GitHub rulesets

| Ruleset | Targets | Rules | Bypass |
|---|---|---|---|
| A | `main` | Block force pushes; restrict deletions. | None, not even admins. |
| B | `main` | Require a pull request; require the CI status checks (`test`). | The deploy key and the maintainer. |
| C | `review/*`, `leep-diverged/*` | Restrict creations, updates and deletions. | The deploy key. |

- A holds for the mirror too: it only fast-forwards `main`.
- B stops everyone else from pushing to `main`. The mirror needs the bypass
  to push lands, and the maintainer to push break-glass fixes.
- The mirror must be able to create, update (with a lease) and delete
  `review/*`, `leep-land/*` and `leep-diverged/*`. Rulesets A and B must not
  match them. C keeps people out of the branches the mirror owns. Leave
  `leep-land/*` open to pushes: that is how people and bots hand work in.

### The land flow

1. Start from a clean working copy on `main` (`leep switch main`)
   and create the review ref: `leep switch -c review/<area>-<desc>`.
2. Commit, then `leep land`, which lands on the review ref. Within seconds
   the mirror pushes `review/<area>-<desc>` to GitHub. Put the
   changelog entry in `changelog.d/<area>-<desc>.md`, not in
   `CHANGELOG.md` (ADR 0088): two review refs then never conflict over it.
   At a release the maintainer runs `scripts/changelog-assemble.sh`.
   A change that adds an ADR runs `scripts/check-adr-numbers.sh --refs
   main` before each land: another review ref may have taken the same
   number under another file name, which no land conflict shows.
   **A ref started on another review ref.** Once the lower ref has landed
   as a squash, start a new ref from `main` and cherry-pick only your own
   commits onto it; do not merge `main` into the stacked ref or land it
   with `--squash`. This server does not record what a squash holds (its
   squash lands print `note: the server does not record what a squash
   holds`), so a merge takes the `main` from before the lower ref as the
   base, and a commit of yours that undoes part of the lower ref is lost
   without a word ([CLI.md](CLI.md#landing-a-branch-as-one-changeset)).
   `leep merge` and `leep land --squash` stop with exit 5 when they see
   this, and print the commands; do not go on with `--against-old-base`.
   They do not see it when the lower ref got more commits after yours
   started on it, and the loss is then silent: copy your own commits
   whenever the lower ref has been squashed.
3. If you want GitHub's CI before landing, open a pull request
   from that branch into `main`
   (`gh pr create --head review/<area>-<desc> --base main`). The body uses
   the sections of the `commit-and-pr` skill. CI runs on it. Otherwise run
   the checks in `CLAUDE.md` yourself.
4. When the checks pass, report the ref, the full tip id, what ran and on
   which tree, what did not run, and `df -h /` to the coordinator, and leave
   the ref where it is. Answer the review by landing more commits on the
   review ref, then report the new tip. A newer push cancels the PR's older
   CI run.
5. When the coordinator says "land it" for the reported tip, squash and land
   on `main` in one command
   ([CLI.md](CLI.md#landing-a-branch-as-one-changeset)):
   ```sh
   leep switch review/<area>-<desc>
   leep land --squash --ref main -F message.txt    # or -m "<PR title>" -m "<why>"
   ```

   If it notes that `main` had moved, the server rebased the squash: run the
   checks for what you touched again on the landed changeset (`--exact`
   refuses instead). On exit 5 nothing landed: `leep merge main`, land on the
   review ref, run the checks and try again.

   By hand, for a `leep` without `--squash`. Stop at the first command that
   fails:
   ```sh
   x=review/<area>-<desc>
   leep switch "$x"        # the review ref's tip, not whatever is on disk
   leep --json status | jq -e '.changes == [] and .merging == null and .picking == null'
   head=$(leep --json log -n 1 main | jq -r '.entries[0].id')
   leep --json log -n 1000 "$x" | jq -e --arg h "$head" 'any(.entries[]; .id == $h)'
   leep reset "$head"      # the id checked above, never the name main
   squash=$(leep commit -m "<PR title>")
   leep --json diff "$x" "$squash" | jq -e '.entries == []'
   leep land --ref main
   ```

   - **Switch first, and require a clean status.** The squash commits the
     working files, not the review ref. Without `leep switch` to the ref's
     tip, commits someone else landed on the review ref since your last
     sync would be dropped silently.
   - **Check the base.** The stack's base is the newest `main`
     changeset in the review ref's history. If `main`'s head is not in
     that history, `leep merge main`, resolve and commit, `leep land`
     on the review ref, wait for CI to pass again, and start step 5 again.
     `leep reset` without `--hard` keeps the working files, so a squash on
     a stale base would hold the old base's files and silently revert
     everything landed on `main` since.
   - **Reset to the checked id.** `leep reset main` would resolve the
     name again, and an agent landing between the check and the reset
     would bring the hazard back.
   - **Diff before landing.** The squash must have exactly the review ref's
     tree: an empty `leep diff "$x" "$squash"`.
   - If `main` moved after the check, the server rebases the single
     squash commit onto the new head (its diff is only the review's
     changes), or refuses on a conflict (exit 5). Then nothing landed: do
     not resolve it there, since CI never ran on that result. Run
     `leep reset --hard --force "$x"`, merge `main` into the review
     ref as above, and start step 5 again.
6. Report the changeset id to the coordinator. The mirror pushes `main` to
   GitHub `main` as a fast-forward. Close
   the PR, if there is one, with the comment `Landed as <sha>`, the commit on GitHub `main`
   (its `Leep-Changeset:` trailer names the changeset).
7. Once the maintainer agrees, delete the review ref
   (`leep branch -D review/<area>-<desc>`). The mirror
   deletes the GitHub branch with a lease.

`leep-git mirror status` lists every review ref. A review ref in
`remote-ahead` or `diverged` means someone pushed to its GitHub branch;
land that work in Leep, then delete the branch.

### Break-glass

When Leep is down or wrong and GitHub `main` needs a fix now:

1. Pause the agents, so nothing lands on `main`.
2. Check that `main` has not moved since the mirror's last push:
   `leep-git mirror status` shows `main` `in-sync`.
3. The maintainer pushes the fix to GitHub `main` (a fast-forward, through
   the ruleset B bypass).
4. With Leep unmoved, the mirror's `--import` fast-forwards `main` to
   the pushed commit, through the land policy. Wait for `in-sync`.
5. Resume the agents.

If something landed in between, `main` reports `diverged` and Leep's
side is on `leep-diverged/main`. Merge it in git and push; the mirror lands
the merge ([Mirror states](#mirror-states)).

### The production environment

`.github/workflows/remote.yml` (a shell command on the server over SSH,
[DEPLOY.md](DEPLOY.md#running-commands-on-the-server-from-github-actions))
runs in the GitHub environment `production`. A repository admin sets it up
once, under Settings > Environments > New environment, `production`:

- **Required reviewers**: the maintainer (and anyone else trusted to run
  commands on the server). Each run then waits for one of them to approve.
- **Deployment branches**: `main` only.
- **Environment secrets**: move `DEPLOY_HOST`, `DEPLOY_USER`,
  `DEPLOY_SSH_KEY` and `DEPLOY_KNOWN_HOSTS` here from the repository
  secrets, so no other workflow can read them.

The workflow needs no change once the environment exists. Until an admin
creates it, the first run creates an unprotected `production` environment,
so set the reviewers before relying on it.

All workflows declare a read-only `permissions:` block (`contents: read`);
none needs to write to the repository.

### Dependabot

Dependabot opens pull requests from its own branches, which cannot be
merged on GitHub. When its CI is green, hand the branch to Leep as a land
branch:

```sh
gh pr checkout NUMBER
git push origin HEAD:refs/heads/leep-land/main/dependabot-NUMBER
```

The mirror lands it onto `main` (rebased like an agent's land),
deletes the land branch and pushes GitHub `main` ([Land branches](#land-branches)).
Close the pull request with `Landed as <sha>`. A branch that conflicts or
holds a merge commit stays as a land branch with the reason in the status;
ask Dependabot to rebase it and push again.

### Rollback

To go back to developing on GitHub alone:

1. Pause the agents. Wait until `leep-git mirror status` shows `main`
   `in-sync`, so GitHub `main` holds everything landed.
2. Stop the mirror container (`docker stop leep-mirror`).
3. In ruleset B, remove the deploy key from the bypass list, then remove
   the deploy key from the repository. Delete ruleset C.
4. Open pull requests on GitHub from the review branches still there, or
   delete them. Nothing is lost: each one is also a ref in Leep.
5. Merge on GitHub again, with the previous `commit-and-pr` skill and
   CLAUDE.md rules (restore them from git history).

To come back, start the mirror again. With `--import`, commits merged on
GitHub `main` meanwhile land in Leep's `main` as a fast-forward if Leep did not
move. If it did, `main` reports `diverged`.

To roll back only the mirror binary to a version without `--ref-prefix`,
drop that flag; the review branches stay on GitHub until deleted by hand.

## Upgrading

The metadata schema is versioned (ADR 0023). Each database records the
migrations applied to it in the `schema_migrations` table; the server knows
the list that was compiled into it. The newest applied version is the
`leep_schema_version` gauge, and `leep-server migrate --status` prints it.
Once the schema is current it also prints whether each write guard is set
(ADR 0128; while a migration is pending it prints none): those are made by
`index-reviews`, not by a migration.

**Procedure.** For every upgrade, whether or not it changes the schema:

1. **Back up** metadata and blobs (`leep-server backup`, [Backup and
   restore](#backup-and-restore)) and check it (`backup-verify`). There is no
   downgrade: going back means restoring the backup, which needs a binary at
   least as new as the schema in the backup. The one exception is the review
   index (ADR 0128): `leep-server index-reviews --undo`, run with the newer
   binary, lets an older one back in without a restore.
2. Look at what the new version would do. With the new binary (for example
   `docker compose run --rm leep-server migrate --status`, or `docker run --rm leep:new migrate --status` with the same `LEEP_META`):
   ```sh
   leep-server migrate --status      # version, history, and what is pending
   leep-server migrate --dry-run     # the SQL of every pending migration
   ```
   Both change nothing. Read the CHANGELOG for anything that needs the old
   servers stopped first. A build of `main` between releases has its notes
   only in `changelog.d/`, in the fragments the running build lacks; there
   can be hundreds, so search them for `older server`, `old servers`,
   `upgrade every` and `locked out`, and read the migration paragraphs
   below for every version that `migrate --status` lists as pending.
3. Apply it, deliberately:
   ```sh
   leep-server migrate
   ```
   It runs all pending migrations in one transaction under a lock, so it is
   all or nothing, and may run beside servers of the previous version when the
   release notes say they can coexist. Run it from one place; if two run at
   once the second waits and finds nothing to do.
4. Start the new servers in place of the old ones, then run `leep-server
   upgrade-index` to see whether this version has indexes to build
   ([below](#upgrading), "Derived kinds that change encoding"). The commands for an install from binaries are in
   [DEPLOY.md](DEPLOY.md#upgrades). With `--no-migrate` (`LEEP_NO_MIGRATE=1`) a server
   refuses to start while a migration is pending, which is how to make steps
   2 and 3 mandatory in a deployment. With one server, the service is down
   from the old server's stop to the new one's `GET /v1/ready`: under a
   second in a rehearsal on 22,000 changesets. Once a migration that older
   servers refuse has run (12 or 13, below), an old server that stops cannot
   start again, so stop each one only to start its replacement.
   A request made while no server listens fails at once with exit 3:
   `cannot reach`, or `stopped answering` when the same command had answers
   before, or, behind a proxy or gateway, its error page (502, 503 or 530)
   as a server error. A request whose connection goes as the server stops
   fails with `the connection to ... was lost before its answer came` or
   `the answer from ... was cut off after N bytes`, also exit 3; for a
   write, the hint says it may have been done. `leep land` sends its land again under the
   same land id (up to 3 times) and keeps the id in the working copy. Run
   again from the same working copy, for the same commit and ref, once the
   server is back, it sends that id again, and a server that records land
   ids (`land-id` in `GET /v1/ready`) answers with the changeset the first
   one made, if it landed, so it never lands twice. From another working
   copy, after a new commit, or against a server without land ids, it is a
   new land: look at `leep reflog <ref>` first. No other command retries,
   so an agent runs it again.
5. Once every server runs a version with the review index (ADR 0128), run
   `leep-server index-reviews` once. It reads only the metadata store, so
   it needs `LEEP_META` (or `--meta`) and no `LEEP_BLOBS`; so does step 6.
   From then on servers without the review
   index are locked out until `index-reviews --undo` has run with this
   version, so keep it installed until then (DEPLOY.md lists what the command
   exits 1 for). Servers that have the review index, older ones included,
   read it and go on.
6. Once every server runs a version that writes `squash-held-v1` (ADR 0129),
   run `leep-server index-squash-holds` once, when the maintainer says so. It
   lists every `squash-of-v1` row in pages, adds the squash to the
   `squash-held-v1` row of each changeset it holds (reads batched, 4
   compare-and-swaps at a time), then sets the `squash-held-complete-v1`
   marker and prints how many squashes and held ids it went through. The
   marker is what turns the feature on: until it is set, merges count no
   squash row and are the merges of before ADR 0129, at the same cost; after
   it, `leep merge` of a branch stacked on a squashed review ref merges
   against the ref's tip. `leep land --squash` and the replay of a stack in
   a land count no squash row either way; `leep land --squash` refuses such
   a branch and says to merge `main` first (CLI.md, "A branch stacked on a
   squashed branch"). Running it again adds nothing and mends a row that
   does not decode
   or is out of order. A squash stored before the update has no
   `squash-of-v1` row and this step cannot add one ("Squash claims" below),
   so a branch stacked on it still merges against the squash's parent:
   copy such a branch's own commits onto a new ref from `main` (CLI.md, "A
   branch stacked on a squashed branch"). It also writes the
   `squash-looks-v1` row (ADR 0138) of every squash that lacks one or whose
   row is damaged, where every held changeset is still stored or in an
   inner squash's looks row, removes looks rows whose squash is no longer
   stored, and prints how many of each and how many squashes stay without
   one; a land through one of those replays a member it cannot judge. A
   server older than ADR 0138 writes no looks row, for its squashes and for
   the copies its lands make, so run the step again once the last older
   server has stopped; it can be run any number of times. Before going back to a version that does not write
   the rows, run `leep-server index-squash-holds --undo`, which takes the
   marker away, so that squashes stored by the older version cannot be
   missed.

**Updating by a full stop.** Leep has no read-only mode, so the way to
update with no write in flight is to stop every writer (the server, the git
mirror, timers), back up and check the backup with the old binary, migrate
and check the store with the new one on a port only the host reaches, then
start the new server. The commands for an install from binaries are in
[DEPLOY.md](DEPLOY.md#upgrades). Index commands (steps 4 to 6) run after the
start, with lands going on. The heads to compare after the stop are the
backup's (`manifest.json`, `refs`), not ones noted while the server still
ran. Whether the way back after the start loses writes depends on the old
build. If it starts on the migrated store, it keeps every write the new
server acknowledged; before it starts, run with the new binary
`index-squash-holds --undo` if the index commands ran and the old build does
not write `squash-held-v1` (step 6), and `index-reviews --undo` if they ran
and it lacks the review index (step 5); the next update forward runs them
again. If it refuses the schema, the way back is a restore, which loses
every write made after the start ([Restoring](#restoring)). Read
`migrate --status` before `migrate` to know which case it is.

**Default: servers migrate on start.** Without `--no-migrate`, a starting
server applies pending migrations itself, as it always created its tables.
This is what a single-container deployment wants, and the same transaction and
lock apply, so a fleet that starts together migrates once. Use `--no-migrate`
whenever you want a change window or the server's database account may not
alter the schema. `gc`, `derive-search`, `verify`, `repair`, `upgrade-index`, `index-reviews`
and `index-squash-holds` follow the same flag.

**First start after the versioning release.** A database made by an older
Leep has no `schema_migrations` table. The first server or `migrate` to open it
inspects the tables, records the migrations they already satisfy (version 1 for
every database that has the ref log) without changing any data, and applies any
that are missing (a database from before the ref log gains its table). With
`--no-migrate` this counts as pending: run `migrate` once.

**Rolling upgrades.** Servers share only the two stores, so old and new
servers can run side by side while a release's migrations are compatible with
both. Servers from before ADR 0023 do not read the version, so they will not
notice a newer schema: do not apply a migration after version 1 while one is
still running, and read each release's notes for whether its migration
tolerates old servers. A server never writes to a schema it does not
understand:

- A database **newer** than the server (`database schema v3 is newer than this
  server (max v2); upgrade the server`) is refused at startup by the server,
  `migrate`, `gc`, `derive-search`, `verify` and `repair`, in every mode.
  Finish the rollout rather than restarting an old server onto the migrated database; to go back, restore
  the backup taken in step 1.
- A migration whose checksum differs from the recorded one (someone edited an
  applied migration, or a build is from a different branch) is refused, naming
  the migration.

A failed migration rolls back completely and leaves the database as it was;
fix the cause and run `migrate` again. Fresh SQLite and Postgres databases
need no setup: the first server creates them at the current version.

**Squash claims (ADR 0129).** Upgrade every server of a store before agents
use a `leep` that sends claims (`leep land --squash` from the release with
ADR 0129). A claim that reaches an older server is ignored: it stores the
squash without a `squash-of-v1` row, and the row can never be added later.
The CLI still lands the squash and says so on stderr (`note: the server does
not record what a squash holds, ...`). A branch made on such a squash merges
against the squash's parent, as every branch did before ADR 0129, and so
does every branch until `index-squash-holds` has run (step 6). An older
server of ADR 0129's first part writes `squash-of-v1` rows but not their
`squash-held-v1` entries; `verify --full` reports those as
`missing_squash_held` once the marker is set (step 6 above).

**Migration 5 (land ids, ADR 0057) on a large Postgres.** The migration adds
two nullable columns to `ref_log` (instant) and builds a unique index on it,
which holds a `SHARE` lock on `ref_log` for the whole build: no ref moves,
so no lands, until it finishes. On a ref log of millions of entries, build
it by hand first, beside the running v4 servers, without blocking writes:

```sql
ALTER TABLE ref_log ADD COLUMN IF NOT EXISTS land_id BYTEA;
ALTER TABLE ref_log ADD COLUMN IF NOT EXISTS land_changeset BYTEA;
CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS ref_log_land_id
    ON ref_log (name, land_id) WHERE land_id IS NOT NULL;
```

(in the schema the servers use). A `CONCURRENTLY` build that fails leaves an
invalid index under that name, which `IF NOT EXISTS` would then accept:
check `SELECT indisvalid FROM pg_index WHERE indexrelid =
'ref_log_land_id'::regclass` is true, and if not, `DROP INDEX CONCURRENTLY
ref_log_land_id` and build it again. Then run `leep-server migrate`, which
finds the columns and index and only records the version.

**Upgrade every server before clients rely on land ids.** A v4 server
ignores `land_id`, so it cannot answer a late retry with the earlier result;
only the landed-copy scan (the last 1024 changesets) protects it. `leep
land` resends a land saved in `state.json` from an earlier run only to a
server whose `GET /v1/ready` lists `land-id` in `features`; against an
older server it stops and says the land may have applied (check `leep
reflog REF`). Other clients that resend across runs should do the same.

**Migration 7 (`changesets.stored_at`, ADR 0059).** Adds one nullable
column with no default: on Postgres and SQLite a catalog change that
rewrites no row, so once it has its lock it is instant on any size, and it
may run beside servers of the previous version. On Postgres that lock is
ACCESS EXCLUSIVE on `changesets` and waits for every open transaction that
read the table, while every new reader and writer queues behind it. **Do
not run it while a backup or `gc --unreachable --dry-run` is in flight.**
On Postgres, Leep's migrations wait at most 5 s for a table lock (`lock_timeout`) and
then fail without changing anything (`could not lock a table within 5s`);
run `leep-server migrate` again when the long transaction has finished. They keep storing changesets without the column,
which read as stored when the migration ran; finish the rollout before the
first changeset condemnation (see [Changeset garbage
collection](#changeset-garbage-collection)).

**Migration 8 (`review_requests`, ADR 0086).** Creates two new, empty
tables and their indexes and touches no existing table, so it takes no lock
another statement waits on and may run beside servers of the previous
version, which never read the tables. Requests are opened only on upgraded
servers; finish the rollout so every server that runs lands also closes
them (a request a v7 server's land satisfied closes at the next listing if
its changeset is on the ref's first-parent chain).

There is no down migration, and a v7 server refuses to start on a v8
database (`database schema v8 is newer than this server`). To go back to v7
without restoring a backup, stop every server and drop what migration 8
added, which loses every review request (nothing else reads the tables):

```sql
BEGIN;
DROP TABLE review_request_reviewers;
DROP TABLE review_requests;
DELETE FROM schema_migrations WHERE version = 8;
COMMIT;
```

The same SQL works on Postgres and SQLite (dropping a table drops its
indexes). `created-by-v1` rows stay in `derived`; v7 servers never read
them. Otherwise restore a backup taken before the upgrade.

**Migration 9 (`sessions`, ADR 0095).** Creates three new, empty tables
(`sessions`, `session_paths`, `session_beats`; on Postgres the last is
`UNLOGGED`) and their indexes, and touches no existing table, so it takes no
lock another statement waits on and may run beside servers of the previous
version, which never read the tables. Sessions are kept only by upgraded
servers; a v8 server's lands do not end sessions, so their sessions stay
active until the next commit of the same agent session or the 24-hour
expiry. `--sessions off` (`LEEP_SESSIONS=off`) keeps none and answers
`/v1/sessions` with 404. Backups leave the tables out, as they do leases:
a restore starts with no sessions.

**Overlap notices (ADR 0096)** need no migration: they read the session
tables of migration 9 and the refs. `--notices off` (`LEEP_NOTICES=off`)
leaves them out of every answer, including the review requests and notes
`GET /v1/notices?addressed=true` adds (ADR 0096 amendment; each part
within 400 ms, else counted in `leep_notices_omitted_total`), and changes
nothing else;
`GET /v1/sessions/{id}/overlaps` still answers. `--default-ref`
(`LEEP_DEFAULT_REF`, default `main`) is the ref a session that never named
its target is taken to land on, for its `landed` notices.
`--session-stale-after` (`LEEP_SESSION_STALE_AFTER`, default `2h`, `off`)
is how long an idle session may stay quiet before it is stale: it then
raises no path notices, claims included, and `leep who` lists it apart,
though it lives until it expires (24h). Agents that died or moved on
otherwise warn everyone near their claims for a day. To see whether they help,
compare land conflicts per 1,000 lands,
`1000 * rate(leep_land_total{outcome="conflicts"}) / rate(leep_land_total)`,
over comparable periods with `--notices on` and `off`, beside the share of
notices followed (`leep_notices_followed_total` over
`leep_overlap_notices_total`, by level). Each server remembers the notices
it has said for 30 minutes, so behind a load balancer an agent may hear one
notice once per server.

There is no down migration, and a v8 server refuses to start on a v9
database. To go back to v8 without restoring a backup, stop every server and
drop what migration 9 added; nothing else reads the tables, and dropping
them loses no history and changes no land (ADR 0095):

```sql
BEGIN;
DROP TABLE session_beats;
DROP TABLE session_paths;
DROP TABLE sessions;
DELETE FROM schema_migrations WHERE version = 9;
COMMIT;
```

**Active sessions per principal** are capped at 1000
(`MAX_ACTIVE_PER_PRINCIPAL`): declaring one more is refused with 400 and
code `too_many_sessions`, and inferring one more is skipped
(`leep_sessions_refused_total`). Each server writes the heartbeats it hears
at most once a minute per session, in one batch every 5 seconds, and sweeps
every minute: sessions not heard from for 24 hours expire, paths of ended
sessions are deleted after 24 hours and the sessions after 30 days.

**Migration 10 (`notes`, ADR 0098).** Creates one new, empty table
(`notes`) and its indexes, and touches no existing table, so it may run
beside v9 servers, which never read it. Notes are kept only by upgraded
servers; `--sessions off` keeps none (the routes answer 404). Unlike
sessions, notes are in backups, and a restore brings them back.

**The tokens file's `kind`.** A token entry may say `"kind": "human"` (or
`"agent"`, the default when absent): notes written with a human token are
trusted as a person's, and only a human owner will be able to endorse a
note. The tokens file refuses fields it does not know, so **upgrade every
server before any tokens file uses `kind`**: a server from before ADR
0098 would refuse the file at startup, or keep its old tokens on SIGHUP
(a failed reload). Mark only tokens a person holds; an agent with a human
token writes notes that rank like a person's. `leep-server gen-token
--kind human` writes the field.

To go back to v9 without restoring a backup, stop every server, drop the
table (losing the notes) and remove `kind` from the tokens file:

```sql
BEGIN;
DROP TABLE notes;
DELETE FROM schema_migrations WHERE version = 10;
COMMIT;
```

**Notes per principal** are capped at 200 open (400 `too_many_notes`), 30
written an hour and 100 a day (429 `rate_limited`, `Retry-After: 60`),
each counted exactly under a per-principal lock. A principal therefore
keeps at most about 3,200 rows (200 open, 30 days of closed ones), about
15 MiB in the worst case. A token writing hostile notes is
answered by reporting them (each agent note is hidden at once) or, for all
of them, `leep-server notes revoke --principal NAME` (uses `--meta`; safe
beside running servers): it retracts every open note of that token, which
stays listable as `retracted` for 30 days. Then take the token out of the
tokens file.

A token that reports to silence others is the reverse case. Each report is
logged (`note reported`, with `note`, `reporter` and `effect`), a hidden
note records `reported_by`, and one principal may hide at most 30 notes
an hour (429 past it). `leep-server notes unreport --reporter NAME` opens
again every note that token hid (`--id N` for one note); the notes get an
agent note's life from their creation back, so one past it is swept.

An endorsement is a person vouching (ADR 0098). When a person's token is
removed, re-kinded to `agent`, leaked, or its name dropped from `OWNERS`,
its endorsements stay until their notes go stale: undo them with
`leep-server notes unendorse --by NAME` (`--id N` for one note; uses
`--meta`; safe beside running servers). Each open note gets its
unendorsed life from its creation back, so one past it is swept.
Endorsements are logged (`note endorsed`, with `note` and `by`).

**Migration 11 (`events`, ADR 0099).** Creates two new tables (`events`,
empty, and `events_epoch`, one random row) and touches no existing table, so it may run beside v10
servers, which never read it. Events are kept only by upgraded servers;
`--sessions off` keeps none (`GET /v1/events` answers 404). The table is
logged (not `UNLOGGED`): its sequence must survive a crash, or cursors
would point past the end. Each server appends its events every 250 ms in
one transaction under an advisory lock, and reads new ones every 250 ms
only while it has long-poll or stream readers, so the load is a few
statements a second per server.

**Event retention.** Events are kept 24 hours (`--events-retention`,
`LEEP_EVENTS_RETENTION`, a duration from `1m` to `24h`; longer is refused
at startup, since an event names session paths that are deleted a day
after the session ends) and swept by every server's per-minute
coordination sweep, oldest first, in steps of 1,000 for up to 5 s a
minute per server, enough for tens of thousands of events a second;
watch `leep_events_oldest_age_seconds`. A reader further behind gets 410
`cursor_expired` and resyncs from state (`GET /v1/notices`,
`/v1/sessions`); a longer retention only helps readers that stop for
longer than a day. At about 300 bytes a row, a day of 100 events a
second is about 2.5 GiB; lower the retention if that is too much. Events
are **not** in backups, like sessions: a restore starts the table empty,
and every reader's old cursor is answered 410 (a restore gives the store
a new events epoch). An append or bounds read waits at most 2 s for the
events lock on Postgres, then fails (counted as dropped).

**Waiting readers** (`GET /v1/events` with `wait` above 0, and streams)
are admitted by their own class, at most 10,000 per server and 64 per
principal (503 `Leep-Refused: events`), and hold no slot of their
token's `concurrency` limit (ADR 0020); the token's rate still applies.
A long-poll waits at most 30 s; a stream closes after 10 minutes, so
every reader re-checks its token at least that often. Shutdown answers
every waiter at once and appends the events still held.

To go back to v10 without restoring a backup, stop every server and drop
the table (losing only events):

```sql
BEGIN;
DROP TABLE events;
DROP TABLE events_epoch;
DELETE FROM schema_migrations WHERE version = 11;
COMMIT;
```

**Migrations 12 and 13 (agent identities, ADR 0112; note anchors, ADR
0115).** Migration 12 creates one new, empty table (`agent_identities`)
and its index and touches no existing table; v11 servers never read it.
Migration 13 changes no column. It builds one index on `notes`
(`notes_planned`, not concurrently: note writes wait for the build), and
it exists so that a server from before it refuses the database, which may
then hold note anchors such a server cannot read. A server refuses any
database whose newest migration is above its own, so a v11 server already
refuses after migration 12 (`database schema v12 is newer than this server
(max v11); upgrade the server`, and v13 after 13). Both may run beside v11
servers, which go on landing, reviewing and writing notes, since a running
server does not check again, but an old server that stops cannot start
again on the migrated database. The way back is restoring the backup of
step 1 with the old binary ([Restoring](#restoring)).

**Open review requests per requester** are capped at 100
(`MAX_OPEN_REQUESTS`, a constant): one more is refused with 400 and code
`too_many_review_requests`. An agent that hits it should cancel requests it
no longer needs (`leep review cancel N`, listed by `leep review inbox
--mine`); requests close by themselves as their changesets land.

**Carried verdicts across rebases** (ADR 0085, 0089). A land the server
replays onto a moved head stores a copy with a new id whose
`leep.rebased_from` names the original; the land policy judged the
original, so its reviews count, and `leep land` says so
(`rebased from ID; reviews of the original count`). A land that conflicts
is resolved by the client in a new changeset naming the original; an
approval of the original carries to it on each reviewed path that is
identical, exactly the server's own rebase of the reviewed change onto the
new head, or both sides' insertions kept where both only added lines at one
place. Anything else needs review again, and `leep review status` names the
original and the first path that differs. On refs with strict land
conflicts (`--strict-land-ref`, ADR 0066) only identical paths carry. The
check costs at most 32 three-way text merges per original (files up to
2 MiB and 10,000 lines), each computed once and cached in process by
content, with at most half the cores merging at a time on blocking threads;
nothing to configure.

**Identical-only paths** (ADR 0092). Owners can keep merged carries off
for a directory with an `OWNERS` line `carry identical` (it covers
every directory below up to a `noparent` file, and a `carry merged` below
cannot undo it), and operators for any path with the review policy's `identical_only_globs`
(`["**/Cargo.lock", "migrations/**"]`); a strict ref still covers every
path, and nothing loosens another source. Both are read from the target
ref's head. `leep review status` says `not carried: P is identical-only
(src/OWNERS)` (or `(policy glob G)`, `(strict land ref)`), and `--json`
gives each path's `carry`. Upgrade every server before adding the policy
key: an older server refuses the file at startup and keeps its previous
config on SIGHUP (`config reload failed`). Upgrade before adding `carry`
lines to `OWNERS` files too: an older server reads them as an owner name
nobody has, which is harmless beside real names but leaves a file with no
other names unapprovable. In a mixed fleet, an older server still carries
merged changes (rebased and union) on identical-only paths for the lands
and status it answers, until it is upgraded too.

Expect more re-approvals there, by design: on a strict ref or an
identical-only path, any edit of the file that lands while a client
resolution of it is pending moves its base, so the resolution needs a fresh
approval. That includes edits approved by an auto rule (`comment_only`,
`whitespace_only`, `docs_only`), which judge the editor's own change, not
the pending one on top. How often owners re-approve is bounded by how often
the file can be edited, the editors' request and land limits; `leep log`
on the file shows who moved the base. Should that prove noisy, a future `noauto`
`OWNERS` line could turn the auto rules off for a directory, so only
owner-approved edits move it; it does not exist yet. Narrow the auto rules
in the policy file meanwhile.

**Derived kinds that change encoding.** A release that changes how a derived
kind is stored gives it a new name, so old and new servers never read each
other's rows; nothing to migrate. The new kind derives on first use, which on
a long history means the first query after the upgrade derives it for the
whole history. One command does the whole job, with the new binary against
the shared stores:

```sh
leep-server upgrade-index                         # plan only: exit 0 nothing to do, 1 work to do
leep-server upgrade-index --yes --jobs 8          # derive what is missing (beside the old servers)
# ... replace the old servers with new ones ...
leep-server upgrade-index --yes --drop-retired --old-servers-stopped   # then drop the old index
```

- The plan reads the history of every ref once (about the time `repair
  rederive` takes to plan) and counts rows without reading them. On
  Postgres it estimates a kind of more than 100,000 rows from the planner's
  statistics, which takes milliseconds where `count(*)` takes about 30 s a
  kind on all of Linux. Estimates are marked `~`. It counts exactly where a
  decision rests on the number: whether a kind has any rows (always exact),
  and whether a kind whose ref heads all have rows is short. An estimate
  below the reachable changesets is checked with a count before the plan
  calls the kind partial. One case is caught only by an exact count: an
  interrupted `repair drop` of a *current* kind that left the heads' rows,
  before autovacuum's `ANALYZE` has seen the delete. After such a drop, run
  `ANALYZE derived` or pass `--exact-counts`. SQLite always counts. For each
  kind this version reads it shows rows, how many reachable changesets lack
  one, and `complete`, `partial` or `missing`; then the retired kinds that
  still have rows (such as `history-tree-v3` with `history-node-v3`) and the
  size of their values; then the steps with estimated time (from the rates
  in PERFORMANCE.md: about 150 changesets a second per free core for
  `history-tree-v4`, 25,000 to 140,000 rows a second for a drop), the disk
  the new rows need against the free space it can see (the SQLite file's
  filesystem, or Postgres's data directory when the role may read
  `data_directory` and the database is on this machine; otherwise it says it
  cannot tell), and the command to reclaim space. It changes nothing.
- `--yes` derives the missing rows exactly as `repair rederive --missing
  --jobs N` does: from each ref's head, parents first, `--jobs` at a time,
  with rows, rate and an ETA every ten seconds. Stop it at any point and run
  it again: it continues. When the index lease it takes has had a holder
  before, a server's warmer or an earlier run, finished or killed, it first
  waits `--index-fence` (60 s by default) for that holder's writes. A run
  that dies (killed, or its host lost) stops renewing its lease, which
  another process may take 6 s after the last renewal (renewals come every
  3 s). A run started meanwhile refuses with `the <kind> index lease is
  held by upgrade-index-...`: run it again a few seconds later; once it has
  the lease it waits the fence again before it derives. If the counts show rows missing behind stored ones
  (a `repair drop` of a current kind that was stopped), it checks every
  reachable changeset and fills those too. It refuses to start when the free
  space is known to be smaller than its estimate (`--skip-space-check`).
- Retired kinds are dropped only with `--drop-retired`, which requires
  `--old-servers-stopped`: servers of the previous version read them, so
  drop only once none is left. The drop is `repair drop`'s walk (ADR 0052),
  after the current kinds are complete. A retired path-history kind
  (`history-tree-v1` to `-v3`) is dropped only once `history-tree-v4` has a
  row for every changeset reachable when the run started, looked up one by
  one, since rows of changesets no ref reaches make a total look complete.
  The lookup reads keys only and takes no lease, so a complete store is
  dropped beside a running server. Only a gap needs that kind's index lease:
  the run then takes it and fills the gap, children first. If a server holds
  the lease, the run derives nothing beside it, keeps the retired kind,
  names the holder and what to do (stop it, or switch it to `--indexing
  off`, and run again), and goes on with the rest. A kind still short is
  reported as `history-tree-v4 has no row for N of the M reachable
  changesets` with `kept <kind>: it waits for history-tree-v4` (`short`,
  `held` and `not_derived` in `--json`), and the run exits 1. Lands made
  while it runs are not waited for: the servers derive those, so a busy
  store does not keep it from finishing. The other retired kinds are caches
  rebuilt on demand and wait for nothing. `--drop-first` drops before
  deriving, for a disk that cannot hold both (path queries then wait for
  derivation until the run has caught up); it looks `history-tree-v4` up
  afterwards in the same way, fills what is missing or reports it and exits
  1, and with `--vacuum` runs `VACUUM (ANALYZE) derived` so Postgres reuses
  the freed space for the new rows.
- It never runs `VACUUM FULL`, which locks the table: it prints the command
  for the backend. `--vacuum` runs the plain, non-blocking `VACUUM (ANALYZE)
  derived` on Postgres after a drop.
- Exit status 0 when done or nothing is left to do, 1 when a plan shows work
  (or a run left a kind incomplete), 2 when it could not run (including
  `--drop-retired` without `--old-servers-stopped`). `--json` prints the
  plan, estimates and report as one object.

The manual steps it runs, for reference: warm the new kind with
`leep-server repair rederive --kind <new kind> --missing` before sending
traffic, and drop the old kind once no server of the previous version is
left (`repair drop` accepts retired kind names; it changes no answer of the
new servers). The path-history index moved from
`history-tree-v1` to `history-tree-v2` this way (ADR 0027), from
`history-tree-v2` to `history-tree-v3` (ADR 0037), and from
`history-tree-v3` to `history-tree-v4` (ADR 0045). The blame cache moved from
`blame` to `blame-v2` (ADR 0065) and then to `blame-v3`, as `blame-v2` rows
could credit lines to a merged branch's changesets that never had them. It
needs no warming: blames are cached when asked for, so the first blame of
each file after the upgrade computes it again, and `repair drop --kind blame`
and `--kind blame-v2` (or `upgrade-index --drop-retired`) delete the old rows
once no old server runs. A server that ran a build of main from 29 December
2026 until blame went on past versions that are not UTF-8 (ADR 0065,
amended 2026-12-31) may hold `blame-v3` rows with the old credits for a
merge's side or a rename's source above such a version: run
`leep-server repair drop --kind blame-v3` once, after no older server runs;
blames are cached again when asked for.

The warmer derives the new
index in the background after the new servers start; on a long history,
rederive first if path queries must not wait for it:

```sh
leep-server repair rederive --kind history-tree-v4          # warm the new index (old servers keep serving from v3)
leep-server repair drop --kind history-tree-v3 --dry-run    # count the old rows (and history-node-v3)
leep-server repair drop --kind history-tree-v3              # delete them once no old server runs
leep-server repair drop --kind history-tree-v2              # rows left from before ADR 0037, if any
leep-server repair drop --kind history-tree-v1              # rows left from before ADR 0027, if any
```

**From `tree-trigrams-v1` to `tree-trigrams-v2`** (ADR 0094). The search
index's directory filters moved to patches on keyframes. Nothing needs
warming ahead of traffic: a new server's warmer derives v2 rows for each
head it sees (the first one whole, later ones as patches), and a search of
a head without them derives them as after an import (`leep-server
derive-search main` does it ahead of time). During a rolling upgrade old
and new servers hold different index leases (`tree-trigrams-v1` and
`tree-trigrams-v2`), so each version derives its own rows; with
`--indexing lease`, give each version an indexer until the old servers are
gone. `--index-kinds tree-trigrams-v1` on a new server still means
the search group, with a deprecation warning; write `search` instead. Then delete the old rows, which on a busy store are most of
`derived`:

```sh
leep-server repair drop --kind tree-trigrams-v1 --dry-run   # count the old rows
leep-server repair drop --kind tree-trigrams-v1             # delete them once no old server runs
```

`upgrade-index --drop-retired --old-servers-stopped` drops them with the
other retired kinds. As with any large drop, autovacuum makes the space
reusable and `VACUUM FULL derived` (or `pg_repack`) returns it to the
operating system.

**From `blob-trigrams-v1` to `blob-trigrams-v2`** (ADR 0102). The search
index's blob rows moved to patches on keyframes. Nothing needs warming
and nothing stops: a v1 row's bytes are a whole v2 row, and a new server
reads a blob's v1 row wherever it has no v2 row yet (while the store holds
any v1 rows, which it counts at most every 10 minutes), so old rows keep
answering. New servers write v2 rows only; old servers ignore them and
derive v1 rows for the few files of a head they find without one. Both
versions share the search group's index lease (`tree-trigrams-v2`), and
whichever holds it warms heads in its own format. Going back to an older
binary works (it derives what it lacks; see "Rolling back" below). Once no
old server runs, delete the old rows; until then the search row retention
deletes the old rows of blobs no head has held for `--search-retention`:

```sh
leep-server repair drop --kind blob-trigrams-v1 --dry-run   # count the old rows
leep-server repair drop --kind blob-trigrams-v1             # copy, then delete, once no old server runs
```

The drop first copies every v1 row whose blob has no v2 row into
`blob-trigrams-v2` (the same bytes; it prints how many): a file unchanged
since the upgrade has only its v1 row, and the directory filters above it
stay, so nothing else would derive it again. `upgrade-index --drop-retired
--old-servers-stopped` drops them with the other retired kinds, and copies
the same way.

**Rolling back past ADR 0102.** Older binaries read only `blob-trigrams-v1`
rows and their warmers stop at a stored directory filter, so after a
rollback the files changed since the upgrade (and every file, once v1 rows
were dropped) have no row they read: with `--indexing local` their searches
derive and store them on first probe; with `--indexing lease` their bounded
searches store nothing and may answer 503 for a broad query on a large tree.
After rolling back a lease-mode fleet, run `leep-server repair drop --kind
tree-trigrams-v2` with the old binary so its warmer derives the heads'
filters again, and with them every missing v1 row (`derive-search main`
does it ahead of traffic). Rolling forward again needs nothing: the
retention's backfill derives any v2 row a current head lacks.

**From `history-tree-v3` to `history-tree-v4` on a large store** (ADR 0045).
`upgrade-index` runs these steps; they are kept here to say what each costs.
The v4 index is about a sixth of v3's size: on all of Linux, where v3 holds
24 GB of values in 25 million rows, v4 should take about 2.5 to 4 GB. With
the old servers still serving from v3:

1. Check that the disk has room for the v4 index beside v3 (a sixth of v3's
   size, plus Postgres overhead), then run the new binary's
   `leep-server repair rederive --kind history-tree-v4 --missing --jobs N`
   against the shared database (see [Indexing a large
   history](#indexing-a-large-history)). It is safe beside running servers,
   derives parents first and can be stopped and run again; with `--missing`
   it skips what is already derived (without it, every stored row is
   recomputed and compared again). On Linux expect hours with one job (v4
   derives at about v3's rate or faster on Postgres: 187 to 247 changesets a
   second on the v2.6.16 slice against 175 to 221 for v3), divided by about
   the number of idle cores.
2. Replace the old servers with new ones. Path queries are answered from v4
   at once.
3. `repair drop --kind history-tree-v3 --dry-run` (it counts without reading
   values: about a minute on Linux), then without `--dry-run`, which deletes
   `history-tree-v3` and `history-node-v3` rows in one walk of the `derived`
   table in storage order, a range of pages per short transaction (ADR 0052).
   It prints rows deleted, the rate, how far through the table it is and an
   ETA every ten seconds. Expect about the time to read the table once and
   write about as much WAL and data: 10 to 20 minutes for Linux's 33 GB
   table on a disk that streams 150 to 300 MB/s (it took 5.5 hours before
   ADR 0052). Make sure `pg_wal` can absorb that write rate: WAL is about
   the size of the table, recycled at each checkpoint. It is safe beside
   running servers; if it is stopped, run it again, which reads the table
   again from the start but has only the rest to delete.
4. Postgres keeps the freed pages for reuse. Soon after the drop autovacuum
   vacuums `derived` (another sequential pass over the table) so the space
   can be reused. To give the space back to the operating system, run
   `VACUUM FULL derived` in a maintenance window (it locks the table and
   needs room for a copy of what remains) or use `pg_repack`. Then
   `ANALYZE derived`.

If the disk cannot hold both indexes, drop v3 first (step 3), start the new
servers and let the warmer (or `rederive`) build v4: path queries wait for
derivation, or derive on demand, until it has caught up.

**Compressing changesets (schema v3, ADR 0053).** Migration 0003 adds an
empty `changeset_dicts` table and changes nothing old servers read, so it
may be applied while servers of the previous version still run (rolling
upgrade). The space saving is a separate step, run once every server is on
this version or later, because older servers cannot read compressed rows:

1. Finish the rollout: no server, `leep-git` importer or tool older than
   this release may still use the database.
2. See what it would do (trains a dictionary in memory, writes nothing):
   ```sh
   leep-server compact-changesets --dry-run
   ```
3. Run it. It stores a dictionary trained on 50,000 changesets of this
   store, then rewrites every plain changeset row in batches; servers keep
   serving, and reads and writes are unaffected (each row reads the same
   before and after). It can be stopped and run again; a later run only
   compresses rows that are still plain. On Postgres each rewritten row is a
   new, smaller row version beside the old one until vacuum, so it needs free
   disk of about half the table.
   ```sh
   leep-server compact-changesets
   ```
   About 4 minutes per million changesets of Linux's size on Postgres
   (PERFORMANCE.md, "Changeset compression"), with the `changesets` table
   about halved. Servers pick up the dictionary on their next read of a
   compressed row, or within a minute for writes; rows a server wrote plain
   meanwhile are compressed by the next run, so run it again after a day or
   on a schedule (it skips compressed rows, but reads every row).
4. On Postgres the old row versions are free space in the table; `VACUUM
   FULL changesets` (locks the table for the copy; minutes on all of Linux)
   or `pg_repack` returns it to the filesystem, then `ANALYZE changesets`.
   On SQLite, `VACUUM`.

Never delete a `changeset_dicts` row: the changesets compressed with it
cannot be read without it. Backups carry both tables. `--retrain` trains a
new dictionary (for example after the history has changed character) and
moves every row to it; the old dictionary stays. A store with fewer than
1,000 changesets is left alone.

**Automatic changeset compaction (ADR 0101).**

> **One-way door.** About 2 minutes (up to 3) after a server of this
> release first starts on a store of 100 or more changesets, it stores a
> changeset dictionary and rewrites rows with it. From then on binaries
> older than ADR 0053 (`leep-server`, `leep-git`, tools from before
> October 2026) cannot read the database, and they do not check
> `store_features`, so they fail on reads instead of refusing to start.
> If any such binary still uses the database, start the new servers with
> `--auto-compact off` (`LEEP_AUTO_COMPACT=off`) until it is gone.

Since ADR 0101 a server
does the above by itself; `compact-changesets` stays for an operator who
wants it now, or a `--retrain`. Two to three minutes after it starts (a
random delay within the last minute), then every
`--auto-compact-interval`, the server trains a dictionary once the store
has 100 changesets (16 KiB), again at 1,000 (60 KiB) and at 10,000 (64 KiB,
the size `compact-changesets` trains, on up to 50,000 of them and 16 MiB),
keeps a first one only if it saves at least 5% counting its own size and a
replacement only if it saves 12% more than the one in force (a replacement
rewrites every row), and compresses the rows not yet on the newest
dictionary. It runs on a thread of its own at the lowest CPU priority, with
one database connection outside the server's pools, and never delays a
land. A dictionary over 60 KiB is never replaced, so one you trained with
`compact-changesets` at its default 64 KiB stays (new rows are compressed
with it); one under that (`--dict-size`, or a store too small to fill 64
KiB) counts as the tier its size falls in and is replaced at the next
tier. A row that does not decode is left alone, logged and counted
(`leep_changeset_compact_corrupt_total`; run `leep-server verify`).

- **Before upgrading to this release**, see the one-way door above.
  Binaries since ADR 0053 read every row, so going back to one of them
  after a dictionary exists is safe.
- On Postgres, a store that was never compacted (an import, say) has every
  row rewritten by the first pass, as `compact-changesets` would; the old
  row versions are free space in the table, reused by later changesets, so
  the database is larger right after the pass (Leep's own history: 9.05 MB
  instead of 8.06; after `VACUUM FULL changesets`, 7.58 MB; see step 4
  above). To choose when
  that happens, run `compact-changesets` yourself first, or keep
  `--auto-compact off` until then.
- Several servers on one Postgres store take turns: each step holds a
  session advisory lock, and a server that finds it held skips the step
  (`outcome="busy"` in `leep_changeset_compact_steps_total`). A dictionary
  id is taken once in any case, and rewriting a row twice is harmless.

| Flag / env | Default | What it does |
|---|---|---|
| `--auto-compact on\|off` / `LEEP_AUTO_COMPACT` | `on` | Compress changeset rows in the background. |
| `--auto-compact-interval D` / `LEEP_AUTO_COMPACT_INTERVAL` | `10m` | How often it looks for work (the first time 2 to 3 minutes after start, or sooner with a shorter interval). A step counts changesets (up to 10,000), trains if a tier is due, and passes over the rows only after a new dictionary. |
| `--auto-compact-min-rows N` / `LEEP_AUTO_COMPACT_MIN_ROWS` | `100` | Fewest changesets it trains a dictionary on. |
| `--auto-compact-batch N` / `LEEP_AUTO_COMPACT_BATCH` | `250` | Rows read and rewritten per statement (one statement per batch on both backends); after each batch it rests three times as long as the batch took (at least 10 ms). |

The log lines "trained a changeset dictionary" and "compressed changeset
rows" (level info) give each dictionary and each pass; the metrics are
`leep_changeset_compact_*` and `leep_changeset_dictionary`
([Metrics](#metrics)).

### Format features

**Format features (schema v4, ADR 0055).** Migration 0004 adds a
`store_features` table. Like 0003, it may be applied beside servers of the
previous version. A row names a format the store's rows use that a server
must understand. `compact-changesets`, and a server's automatic compaction
(ADR 0101), record `changeset-zstd-dict` before they store a dictionary
(so a store that never gets one is never marked), and the migration records it for a store compacted
before the table existed. A server, or any `leep-server` tool, that opens a
store naming a feature it does not know refuses to start:

```
the metadata store uses format features this server cannot read (some-feature);
a newer leep-server wrote them. Upgrade this server
```

Upgrade that binary. Do not delete the row: the rows it describes are
already written, and an older binary would fail on them anyway.
`leep-server verify` and backups behave the same way, and backups carry the
table.

One feature can be taken back: `review-by-changeset`, which
`leep-server index-reviews` records (ADR 0128). To go back to a binary from
before it, run `leep-server index-reviews --undo` with the newer binary. A
backup taken after `index-reviews` carries the feature, so an older binary
refuses to restore it, as it refuses `verify` and `backup` on the store. To go
back through a backup, run `--undo` before taking it, or restore it with the
newer binary and then run `--undo`.

`gc --retire-mark-rows` records `gc-mark-segments` (ADR 0103) before it
deletes the `gc-mark-v1` rows, because a `gc` from before ADR 0103 would
trust what is left of them half way; run it only after every binary is
upgraded.

A server in `--derived-segments retire` records `derived-segments` (ADR
0104) before the first `skiplist` or `history-tree-v4` row it deletes,
because a binary from before ADR 0104 would derive whole histories again
without them and its `gc` would delete the segments holding them; set
`retire` only after every binary is upgraded (see
[Derived segments](#derived-segments)). It records `derived-segments-2`
(ADR 0105) before the first `generation`, `last_merge-v1`, `root_tree` or
`log-filter-v1` row it deletes, because an ADR 0104 binary reads only the
first family: it would derive those kinds again from the root, and its
`gc` would delete the second family's segments as orphans.

The check only protects against binaries that have it. **Servers from
before this release do not read the table**, and those from before ADR 0053
cannot read compressed rows. So for this release the rule above still
holds: no server, importer or tool older than ADR 0053 may use the
database when `compact-changesets` runs. From now on, a format change that
old servers cannot read is refused by them at startup, instead of failing
their reads.

## SQLite or Postgres

SQLite takes one writer at a time, and every commit and every land writes,
so it caps how many lands a server makes however many agents push. Move
to Postgres before agents commit and land without pause in numbers that
reach that cap, or once land latency grows with the number of agents.
Measured 2026-12-23 ([PERFORMANCE.md](PERFORMANCE.md#agents-on-separate-branches)):
real `leep` agents, each committing and landing on its own branch
without pause. Agents, server and database all shared one 8-vCPU
machine.

| Agents | SQLite: lands/s, land p50 | Postgres: lands/s, land p50 |
|---|---|---|
| 8 | 78.7, 40 ms | |
| 32 | 68.3, 211 ms | 117.3, 130 ms |
| 128 | 58.9, 0.94 s | 96.5, 0.63 s |

On SQLite, lands per second fell as agents were added while the machine
stayed 56 - 69% busy, so the database was the limit; Postgres did 72%
more at 32 agents and 64% more at 128, with the shared machine then the
limit (80 - 82% busy). A server on its own machine, with the agents
elsewhere, goes further on Postgres. These agents never paused; agents
that think between changes land far less often, so the cap matters only
once their lands add up to it.

## Connection pool and caches

Two settings size a `leep-server` process. Both are global flags, so they
apply to the server and to its tools (`verify`, `repair`, `upgrade-index`,
`gc`, `derive-search`):

| Flag / env | Default | What it bounds |
|---|---|---|
| `--meta-pool-size` / `LEEP_META_POOL_SIZE` | 16 | Connections this process opens to a Postgres metadata store for requests, derivation and tools. SQLite ignores it. Each use of an open one starts with a check that it works and is outside a transaction, `CLOSE ALL`: `pg_stat_statements` counts it once per use, and `pg_stat_database` as a transaction. After a restart or failover of the database each dead idle connection is replaced when it is next used. Each logs one WARN, ``error from `before_acquire` ``, with the reason, such as `terminating connection due to administrator command`. The same WARN with `current transaction is aborted` means that a connection was left inside a failed transaction; it is replaced too. |
| `--meta-land-pool-size` / `LEEP_META_LAND_POOL_SIZE` | an eighth of `--meta-pool-size`, at least 4 | Further Postgres connections reserved for land leaders (ADR 0067), opened on first use. `0` reserves none. SQLite ignores it. |
| `--meta-index-pool-size` / `LEEP_META_INDEX_POOL_SIZE` | a sixteenth of `--meta-pool-size`, at least 4 | Further Postgres connections reserved for the index warmer (ADR 0073), opened on first use (only by a server that warms). `0` reserves none. SQLite ignores it. |
| `--meta-pool-min` / `LEEP_META_POOL_MIN` | 4 | The server's warm floor (ADR 0084): connections opened at startup and kept open, this many of `--meta-pool-size` and of the land reserve and one each of the index and lease pools (10 at the default). `0` opens every connection on first use. Server only: commands (`gc`, `repack`, `migrate`, `backup`, ...) always open lazily. SQLite ignores it. |
| `--derive-cache-bytes` / `LEEP_DERIVE_CACHE_BYTES` | 541065216 (516 MiB) | The in-memory caches of derived indexes: path-history nodes, parts and roots (148 MiB), tree nodes (64 MiB), nodes of unstored trees derived on read (32 MiB, ADR 0069), search's directory filters (64 MiB), skiplists read by blame and filtered logs (32 MiB), the filtered-log caches (128 MiB), and derived segments' decompressed blocks (16 MiB) and data blobs (32 MiB, ADR 0104). Each entry is charged what it keeps on the heap: its value, the `Arc` and map slot that hold it, and malloc's rounding, so the caches hold about this, within about 20% (glibc on Linux, where it was measured). The ancestry and skiplist caches are bounded by entries, about 178 MB together by default, and the origins of unstored trees about 22 MB more; they scale by the same factor. |
| `--batch-frame-cache-bytes` / `LEEP_BATCH_FRAME_CACHE_BYTES` | 134217728 (128 MiB) | The zstd frames of blobs that `POST /v1/blobs/batch` answers packed (ADR 0148), so clones after the first are not compressed again; clones that start at the same moment may each compress. Least recently used first; an entry used in the last 5 minutes is never pushed out, so a tree that packs to more than this keeps the part it holds useful instead of each clone evicting what the next reads first. The limit of that rule: while one tree that fills the cache is cloned at least every 5 minutes, another tree gets no room, and `leep_batch_frame_cache_misses_total` keeps rising; raise this. A frame over an eighth of it is not kept. When its table is full and a doubled one does not fit beside what it holds, it keeps that table and moves the entries into a new one of the same size, for that moment holding both: one table more than it counts, at most 42 MB at the default with entries of blobs that stay raw alone. `0` turns it off. |
| `--malloc-trim-bytes` / `LEEP_MALLOC_TRIM_BYTES` | 67108864 (64 MiB) | Linux with glibc: give freed memory back to the kernel once more than this is resident and not in use, looked at every 10 s. `0` leaves it to malloc. See [Malloc arenas](#malloc-arenas). |

`--cache-bytes` (256 MiB) is separate: it caches blobs.

**When the database cannot be reached.** A request that fails because the
Postgres metadata database is down, restarting, failing over, out of
connections (`max_connections`), or because no pooled connection came free
within the pool's 30 s wait, is answered 503 `unavailable` with
`Retry-After: 2`, and logged as a WARN with the driver's words under the
request id. The answer never carries `Leep-Refused`: the request may have
taken effect before the database stopped answering (a land under a land id
is safe to send again and answers `Landed` if it had; `leep land` does so).
Its text says the database is not reachable, that this is usually short,
and to try again, and that a request changing something may have been
carried out, so to look before repeating it; it names no host or user. Every other database error (a
statement timeout, a lock timeout, a full disk, a constraint) stays a 500.
The server needs no restart: the next request opens a new connection, and
dead idle ones are replaced as above. The 5xx alerts (`LeepServerErrors`,
`LeepLandErrors`) count these 503s, so an outage longer than a few minutes
still pages. SQLite is unchanged: a busy database or a full disk is a 500.


### Memory per process

What one `leep-server` process holds, at the defaults. The metrics name
in brackets shows each part.

| Part | Bound | Default |
|---|---|---|
| Derived-data caches (`leep_derive_cache_bytes`) | `--derive-cache-bytes`, which charges each entry its value, `Arc`, map slot and malloc's rounding (within about 20% of malloc's count with glibc on Linux) | 516 MiB |
| Ancestry and skiplist caches (`ancestry`, `new-skiplists`) | scaled with `--derive-cache-bytes`: the ancestry cache by bytes, 290 for each of its 2^18 entries a map once held, its tables' room and entries' parents included; skiplists by entries, about 800 bytes a skiplist of 17 | about 152 MB and 26 MB |
| Origins of unstored trees (ADR 0069; `unstored-tree-origins`) | entries, scaled the same way; about 130 bytes an origin and 74 a depth | about 22 MB |
| Blob cache (`leep_blob_cache_bytes`) | `--cache-bytes`, which bounds what it keeps alive, about 300 bytes of bookkeeping a blob included: it holds copies, never slices of a batch upload's body (ADR 0134) | 256 MiB |
| Batch frame cache (`leep_batch_frame_cache_bytes`) | `--batch-frame-cache-bytes`, frames as malloc allocates them, the map's table and the order's nodes included (ADR 0148), and a second table for the moment of a rebuild; resident, it measured up to 1.35 times what it held when it counted 160 bytes an entry, about 15% short | 128 MiB (about 160 MB resident when full, worked out from that) |
| Decoded pack objects (`leep_pack_cache_bytes`) | fixed, bookkeeping included as for the blob cache | 64 MiB |
| Land queues and the land fast path (ADR 0066), per ref with a land here | refs with a land in the 20 minutes before the server's last land; a server that stops landing keeps its last ones. Per ref 32,768 tips (a few MB), 2^20 paths and directories | about 4 KB a ref (100,000 refs measured 373 MiB), and about 60 to 90 B per path and directory the ref wrote |
| Notices said to each session (ADR 0096; `leep_notices_remembered_bytes`) | sessions that heard one in the last 35 minutes, less those that ended here 5 minutes or more before the last purge and did not come back, counted when notices were last looked for, never over 100,000 | about 0.6 KB a session with one or two notices |
| Repack's walk, then its base objects | while a repack runs | the walk: tree nodes of heads whose trees are not stored (ADR 0069), up to 86 MiB of their encoding (`leep_repack_walk_node_bytes`). That is not a bound on the memory: each node also takes a map entry, so it depends on their size. At the cap, about 125 MiB on a store of 68,000 lands, and 250 to 300 MiB if the nodes were only about 60 bytes each; then base objects, up to 256 MiB |
| Repack's own derived-data caches (`leep_repack_walk_cache_bytes`) | `--derive-cache-bytes`, for a second set beside the server's, not in its gauges | empty once no repack has walked the store for five minutes; before that 99 to 123 MiB by the gauge at the default, on two stores of about 65,000 lands; the ancestry cache in them grows with the store |
| Request bodies (`leep_request_body_bytes_in_flight`) | `--max-inflight-bytes` | 1 GiB |
| Pack and derived segment indexes (`leep_blob_pack_index_bytes`, `leep_derived_segment_index_bytes`) | the repository's size | about 40 to 50 B per object or row |
| Segment profiles (in `leep_derived_segment_state_bytes`) | the repository's size | 8 B per segmented search row (`content-v1`), about six a land of two files, and 33 B per keyframe a segment's patches stand on, once a segment: about 30 B a row in all, and 9.7 rows a land, on the store a three-hour soak left. The gauge also counts the live walk's table of files and tree nodes (its own row below). With that table it was 39 MiB on that store of 68,000 lands, about 0.6 KB a land, and it grows with the store without a bound |
| Rows a derived segment pass has listed | the rows not yet in a segment, or in one and not yet deleted | 85 to 165 B per key while a pass runs |
| Merged derived segment indexes (`leep_derived_segment_merged_bytes`) | the repository's size | about 18 B per segmented row, on top of the segment indexes |
| Live walk of a derived segment pass (ADR 0106) | the blobs and tree nodes the heads of the search retention window hold (`--search-retention`, 14 days); a land adds about one per directory above its files and one per file | about 37 B each between passes (in `leep_derived_segment_state_bytes`), up to about 300 B each while it walks (at most every 10 minutes): 93 MB at the peak after 60,000 lands of two files. While it walks also the decoded tree nodes of one batch, about 150 B an entry: up to 262,144 entries (40 MB) and one read past them: at most 64 nodes, or, where the store knows the nodes' lengths before reading (packed nodes), up to 1,024 nodes holding at most 8 MiB as read, decompressed, with the batch (but one node), so a directory of tens of thousands of entries makes hundreds of MB only where its versions are not yet packed, as before; for a head whose tree is not stored (a ref set straight at a changeset that never landed) also every node its changesets rewrote, for up to 64 such heads at once |
| Directory filter expiry (ADR 0109; about once a day) | the directories no head of the search retention window holds whose filters are still stored, times the subdirectories of each that are such too | 32 to 64 B for each such pair and at least 128 B for each directory with such a subdirectory, and the decoded tree nodes of one read, at most 64: about 1 GB for 64 versions of a directory of 100,000 entries |
| Freed memory malloc keeps | `--malloc-trim-bytes` paces the trim; not a bound | 64 MiB above what the last trim could not give back |

The caches fill over hours: the ancestry cache holds 2^19 changesets, and
the byte-bounded caches fill as reads reach older history. How much a
process holds depends more on how many lands the store has than on how long
it ran. Measured with leep-soak (50 agents, its usual mix of lands and
reads, no large uploads) on 8 CPUs with PostgreSQL, two malloc arenas and
the caches at their defaults, landing about 30 a second:

| Lands in the store | In use, caches included | Resident |
|---|---|---|
| 34,000 | 0.9 GB | 1.2 GB |
| 71,000 | 1.3 GB | 1.7 GB |
| 100,000 | 1.5 GB | 1.9 GB |
| 131,000 | 2.0 GB | 2.4 GB (2.5 GB at its highest) |

The indexes explain little of the last step: they grow by about 1.7 KB a
land, some 50 MB there. In another run with heap profiles the repack's walk
and base objects held 270 to 470 MiB most of the time from 76,000 lands on,
at that rate of lands (measured while the walk still kept its nodes
decoded). The last step itself was not profiled, so the rest of
it is not explained.

**So 2 GB is not enough for the defaults** once a store has tens of
thousands of lands. There, start with `--derive-cache-bytes 268435456
--cache-bytes 33554432 --batch-frame-cache-bytes 16777216` and lower
`--max-inflight-bytes` (1 GiB) to what is left for uploads. With the caches
filled by reads the three took about 0.5 GB off (below); a long run with all
three was not measured. A crowd takes longer with them. 4 GB fits the defaults at
the sizes above, with 1 GiB of uploads in progress.

**How many agents at once a small server carries.** A crowd is agents that
all land one change on one ref at the same moment, with their reads before it,
on 8 CPUs with PostgreSQL outside the limit. The agents are a test program
that keeps asking for as long as it is refused, not `leep`. Rows marked * were
measured with today's cache defaults on 28 and 29 December 2026; the others on
several builds of 27 and 28 December, which had `--derive-cache-bytes` at 468
MiB by default, some with a single run, so the edges are rough. Without any
history and with the defaults:

| Memory | All landed | Killed |
|---|---|---|
| 512 MB | 5,000 in 14 to 17 s (seven runs, 458 MB at most) | at 6,000 and at 8,000 (one run each) |
| 1 GB * | 12,000 in 35 to 36 s (three runs, 862 MB at most) | at 14,000 (one run) |
| 1 GB | 10,000 (one run), 12,000 in 30 to 47 s (six runs, 858 MB at most) | at 14,000 (two runs), 16,000 (one), 20,000 (three) |
| 2 GB | 20,000 in 55 to 78 s (seven runs, 1.2 GB at most) | |
| 4 GB | 20,000 in 65 to 70 s (four runs, 1.2 GB at most) | |

With 300,000 changesets of imported history and five minutes of reads to fill
the caches first. In the rows marked * the server had made the history's index
before that; in the others it had not. "Small" is `--cache-bytes 33554432
--batch-frame-cache-bytes 16777216 --max-inflight-bytes 268435456`, with the
`--derive-cache-bytes` named beside it:

| Memory | Settings | Agents | Result |
|---|---|---|---|
| 512 MB | small, 64 MiB | none | killed by the reads, before any agent came (two runs) |
| 1 GB * | defaults | 3,000 | killed by the reads after 106 s (one run) |
| 1 GB * | small, 64 MiB | 3,000 | all landed in 8 to 10 s (three runs, 628 MB at most) |
| 1 GB * | small, 128 MiB | 3,000 | all landed in 7 to 9 s (three runs, 683 MB at most) |
| 1 GB * | small, 256 MiB | 3,000 | all landed in 8 s (three runs, 796 MB at most) |
| 1 GB * | small, 64 MiB | 8,000 | all landed in 25 and 34 s, 906 MB at most |
| 1 GB * | small, 128 MiB | 8,000 | all landed in 23 and 24 s, 954 MB at most: nothing to spare |
| 1 GB * | small, 256 MiB | 8,000 | killed in both runs, after 1,060 lands and after 149 |
| 1 GB | small, 64 MiB | 20,000 | killed after 756 lands (one run) |
| 2 GB | defaults | 3,000 | all landed in 10 s, 1.3 GB at most (one run) |
| 2 GB | defaults | 8,000 | all landed in 26 s, 1.8 GB at most (one run) |
| 2 GB * | defaults | 20,000 | all landed in 65 to 74 s (three runs, 1.83 GB at most) |
| 2 GB | today's defaults | 20,000 | all landed in 102 and 133 s, 1.84 GB at most; killed after 10,196 lands in a third run |
| 2 GB * | small, 64 MiB | 20,000 | all landed in 169 to 189 s (three runs, 1.15 GB at most) |
| 2 GB * | small, 128 MiB | 20,000 | all landed in 108 to 126 s (six runs, 1.06 GB at most) |
| 2 GB * | small, 256 MiB | 20,000 | all landed in 86 to 109 s (three runs, 1.14 GB at most) |
| 2 GB * | small, 128 MiB, but uploads at their default | 20,000 | all landed in 97 to 99 s (three runs, 1.29 GB at most) |
| 4 GB | defaults | 20,000 | all landed in 91 s, 2.0 GB at most (one run) |

**The derive cache decides how quick logs are.** On the same store, one
reader after the five minutes of reads, on 1 GB and 2 GB alike. The first
read of a log took up to 3.5 s with any size; these are the second and third:

| `--derive-cache-bytes` | Most in use during the reads | Log of a file with 1,499 changes, `limit=1000` | The same, all of it | Log of a directory, `limit=1000` |
|---|---|---|---|---|
| 64 MiB | 540 to 612 MB | 1.2 to 1.6 s | 1.8 to 2.3 s | 0.12 to 0.35 s |
| 128 MiB | 613 to 654 MB | 0.3 to 0.8 s | 1.7 to 2.7 s | 0.02 to 0.04 s |
| 256 MiB | 749 to 775 MB | 0.02 to 0.04 s | 0.06 to 0.22 s | 0.02 to 0.04 s |
| 516 MiB, all defaults, 2 GB only | 1,238 to 1,284 MB | 0.03 to 0.04 s | 0.04 to 0.05 s | 0.02 to 0.03 s |

**So:**
- 20,000 at once want 2 GB for a new store and 4 GB for one with a history.
- On 1 GB with a history, set the small caches with 128 MiB. 256 MiB leaves
  too little for a crowd, and with 64 MiB the log of a busy file takes over a
  second each time.
- On 2 GB with a history, set them with 256 MiB. A crowd of 20,000 then takes
  longer than with the defaults, but leaves 0.9 GB to spare instead of 0.2.
- None of these settings makes 1 GB safe for a store that keeps growing.

If a larger crowd can reach a server of 1 GB without a history, lower
`--max-connections`: with 3,495 it landed 20,000 in 54 to 66 s with 828 MB at
most (four runs). It was not measured with a history. At 512 MB the cap alone
did not help: 20,000 killed the server with 1,747, 2,600 and 3,495 (one run
each, on a trial build). With smaller caches as well, one run landed them in
147 s and another was killed.
A cap has a price. Callers past it wait in the listen backlog, and those past
the backlog get no answer to their connect
([Connections](#connections)): in three of the four runs 855 to 2,753 tries to
connect ended that way after 10 s. The agents there tried again; `leep` gives
up. Health checks on the main port wait like everyone else: they went
unanswered for up to 61 s, long enough for an orchestrator to restart the
server in the middle of the crowd. Probe the metrics port of such a server
([Probes](DEPLOY.md#probes)).

Indexes do not shrink with a compaction or repack, which keep the same rows
and objects. Only expiry and GC remove rows.

On a host with many small repositories, one process each, size the caches
to the repositories, not to the defaults: `--derive-cache-bytes 134217728`
and `--cache-bytes 33554432` and `--batch-frame-cache-bytes 16777216` bring
the bounded parts to about 250 MB, and
the ancestry and skiplist caches shrink with the first. With 67108864
(about 180 MB) every log of a file with 1,000 changes took over a second
in a store of 300,000 changesets (above). Lower
`--max-inflight-bytes` to what the host can spare for uploads.
`leep_derive_cache_bytes` against `leep_derive_cache_limit_bytes` shows
whether a smaller cache is full; a full cache is not a leak.

### Readiness while a pack index loads

A packed blob store (filesystem or object store, ADR 0070) lists its packs
and reads their indexes on first use: about 321 MB at 1M changesets, which
on a cold page cache took longer than `--ready-timeout`. The server starts
that load in the background as soon as it builds its routes, and until it
ends `GET /v1/ready` waits at most `--ready-timeout` for it, then answers
503 with `{"store":"blobs","reason":"loading"}` without probing the blob
store, so a slow load is never counted as
a `timeout` in `leep_ready_checks_total`. `/v1/health` is unaffected. When
the load ends the server logs `blob store loaded` with `elapsed_ms`, and the
next check is the usual one. If the load fails, the server logs
`blob store warm-up failed` and readiness reports the failure through its
normal check. Keep the rotation probe's failure threshold longer than a cold
start takes (watch `elapsed_ms`), or the balancer may restart a server that
is only loading; restart on liveness only.

### Malloc arenas

On Linux with glibc the server limits malloc to two arenas
(`mallopt(M_ARENA_MAX, 2)` before it starts any thread), as the importer
does. By default glibc makes up to eight per CPU and each keeps the memory
freed in it: at 1M changesets the server held 2.7 GB resident with 1.19 GB
in use over 32 arenas. To choose another limit, set `MALLOC_ARENA_MAX` in
the server's environment (for example `8`, or `1`); when it is set the
server leaves it alone. Other allocators (musl, macOS, Windows) are
unaffected.

The server builds its async runtime before any other thread allocates, and
waits up to 1 s for the runtime's workers to start before it goes on. In
glibc a thread keeps the arena it got at its first allocation, the first one
whose lock it finds free. While the thread that built the runtime was still
allocating, two workers could take the same arena and then wait on one lock
until the server stopped: on 2 CPUs, 10 of 40 starts served pages at about
half speed. In 20 starts each, run in turns, 3 were slow without the wait and
none with it (one tree of 200,000 paths, paged 10,000 at a time by 16
clients). With more workers than arenas the
workers still share; with `MALLOC_ARENA_MAX` set to the server's CPUs each
has its own. On 4 CPUs four arenas served 232 pages a second with the wait
and 168 without it (10 runs each), against 112 with two arenas, at the
memory cost given under "When to set 8". If a worker has not started within
1 s, the server goes on without it. The wait runs only with glibc.

**When to set 8.** With two arenas the threads of a server with more than two
CPUs wait for each other whenever they allocate, which shows when many agents
land at once. If the server has more than two CPUs and memory to spare,
`MALLOC_ARENA_MAX=8` makes such bursts faster, but it takes that memory: plain
8 arenas failed our memory soak every time, five of five (2026-12-27, see
below). Seconds until every agent had landed one change (Postgres, one ref,
small test programs on the server's machine, medians of three runs, measured on
2026-12-27 at commit bfcdbe0f), by how many landed at once: 5,000 changes at
16, 8,000 in the other columns. The machine had 8 CPUs (four cores); for the
rows with 4 the server was held to 4 of them (`taskset`):

| Server's CPUs | Arenas | 16 at once | 64 | 256 | 1,024 |
|---|---|---|---|---|---|
| 4 | 2 | 12.7 | 16.5 | 13.9 | 13.8 |
| 4 | 4 | 11.6 | 14.6 | 11.1 | 12.5 |
| 4 | 8 | 11.7 | 12.7 | 9.9 | 11.2 |
| 8 | 2 | 13.4 | 16.4 | 14.3 | 15.5 |
| 8 | 8 | 11.2 | 10.3 | 8.5 | 9.2 |
| 8 | 16 | 10.8 | 10.5 | 7.8 | 8.5 |

With the server held to 2 CPUs (one core) more arenas gained nothing: 2, 4
and 8 arenas took 18.7, 18.0 and 19.1 s at 64 at once, and 17.7, 18.2 and
20.4 s at 256, where every run with 8 was slower than every run with two. One
agent at a time was as fast with 8 arenas as with two on any of the servers.

**What it costs.** The default stays at two because every 50-minute soak with
more arenas and no other change held more memory than the soak allows. Each
row is one such steady soak (`leep-soak`, 50 agents, about 6 lands/s,
Postgres, small caches, 8 CPUs) and gives resident memory over the
configured bounds in MiB; the soak allows 384. "At the end" is the one sample
the soak judges; the other columns are the last ten minutes, 60 samples with
the one taken as the load stopped.

All of them ran on 2026-12-27 on code from before commit ffae1c5a, and none was
repeated since. Later that day f352d67d, dbb5b1b4 and 960be284 lowered what
creates, waiting lands and idle refs hold, and from f318ffc8 on the soak counts
more of the segment compactor's memory among the bounds, so the same soak would
read otherwise today: take the table for the difference between the settings,
not for what a server holds now. "Walk fix": yes with an earlier version of
commit bfcdbe0f, which bounds the live walk of a segment pass by what is live;
that commit reads the trees in smaller steps and was not soaked for this table.

| Arenas | Seed | Walk fix | At the end | Median | Highest | Samples over 384 | Land p99, ms |
|---|---|---|---|---|---|---|---|
| 2 | 1 | no | 383 | 371 | 445 | 19 | 52 |
| 2 | 2 | no | 299 | 359 | 406 | 6 | 60 |
| 2 | 11 | no | 292 | 362 | 474 | 16 | 67 |
| 2 | 2 | yes | 270 | 336 | 392 | 3 | 47 |
| 2 | 3 | yes | 371 | 335 | 418 | 2 | 52 |
| 2 | 11 | yes | 373 | 303 | 373 | 0 | 93 |
| 4 | 2 | no | **443** | 409 | 596 | 42 | 45 |
| 8 | 1 | no | **708** | 459 | 847 | 53 | 42 |
| 8 | 2 | no | **518** | 430 | 563 | 47 | 41 |
| 8 | 3 | no | **481** | 454 | 520 | 58 | 41 |
| 8 | 2 | yes | **437** | 410 | 506 | 46 | 43 |
| 8 | 3 | yes | **474** | 418 | 505 | 45 | 42 |
| jemalloc | 2 | no | **418** | 486 | 621 | 53 | 34 |
| 8, tuned | 11 | no | 305 | 318 | 420 | 4 | 54 |
| 8, tuned | 11 | yes | 348 | 289 | 351 | 0 | 81 |
| 8, tuned | 2 | yes | 381 | 317 | 381 | 0 | 60 |
| 8, tuned | 3 | yes | **523** | 317 | 523 | 4 | 61 |

So at this load 8 arenas held 71 to 88 MiB more than two at the median of the
last ten minutes, and 103 to 325 MiB more at the end (four pairs with the same
seed and build). The seed 11 soaks, and the tuned ones, ran two at a time on
one machine, so compare their latencies only with each other.

"Tuned" is 8 arenas with a fixed 128 KiB `MALLOC_MMAP_THRESHOLD_` and a look
at malloc every 3 s instead of 10. By the median of the last ten minutes it
held 14 to 44 MiB less than two arenas with the same seed and build, but at
the end it held more in three of the four pairs, and one of those soaks ended
far over the limit, so it is not the default either. The fixed threshold also
has a price: glibc then maps and unmaps every larger buffer, and reading files
of 1 MiB took 1.8 to 2.5 s where it took 0.6 to 0.7 s (600 files read five
times, 16 at once, 4 CPUs, three runs, that day, with the earlier version of
the walk fix), with 8 to 10 times the page faults of 8 plain arenas.

**Many readers.** The tuned setting was also measured with 1,000 agents that
mostly read (20 reads for each land, one second of thought between requests)
for ten minutes after a history of 60,000 changes, on Postgres, that day with
the earlier version of the walk fix (so before the memory changes named above),
the server held to 4 CPUs. Latencies are p50 / p99 in ms of the reads that were
answered, two runs of each. The server refused many reads under this load, most
of them searches; the last column counts all kinds:

| Setting | Look at malloc | Lands/s | Land | Log | Blame | Search | Peak memory, MiB | Searches answered / refused | Reads refused |
|---|---|---|---|---|---|---|---|---|---|
| 2 arenas | 10 s | 34.3 | 128 / 590 | 13.1 / 209 | 34 / 385 | 164 / 957 | 1,407 | 5,960 / 63,127 | 102,885 |
| 2 arenas | 10 s | 34.8 | 112 / 301 | 11.1 / 128 | 34 / 266 | 166 / 509 | 1,381 | 6,557 / 63,280 | 99,564 |
| 8, fixed threshold | 10 s | 38.3 | 26 / 125 | 2.7 / 66 | 8.2 / 71 | 58 / 158 | 1,461 | 17,110 / 59,613 | 68,452 |
| 8, fixed threshold | 10 s | 38.3 | 27 / 132 | 2.7 / 62 | 8.2 / 72 | 59 / 165 | 1,437 | 16,933 / 59,639 | 68,475 |
| 8, tuned | 3 s | 38.4 | 26 / 104 | 2.7 / 61 | 8.3 / 64 | 60 / 146 | 1,380 | 16,889 / 59,865 | 67,890 |
| 8, tuned | 3 s | 38.0 | 28 / 166 | 2.9 / 87 | 8.5 / 83 | 62 / 194 | 1,352 | 15,979 / 60,374 | 70,951 |

So search did not keep up with this load in any setting: of the searches sent,
two arenas answered 9% and 8 arenas 21 to 22%. The rows with 10 s are what
`MALLOC_ARENA_MAX=8` with `MALLOC_MMAP_THRESHOLD_=131072` gives; the 3 s were
a test build's. This is not a recommendation: the 10 s setting has no
50-minute soak here, and the 3 s one failed one of four. Two runs show the
direction, not exact figures, and plain 8 arenas was not in this test, so it
does not say how much of the gain is the arenas' and how much the threshold's.

Two arenas still keep what is freed in the middle of them. A repack, a
derived segment pass or a burst of searches allocates many small objects
and frees them again, and glibc returns only the free memory at the top of
an arena, so those pages stayed resident. Every 10 s the server compares its
resident memory with what malloc has handed out, and when more than
`--malloc-trim-bytes` (64 MiB) is free it calls `malloc_trim`, which gives
back every free page. Some memory cannot be given back (pages that still
hold one live object, thread stacks), so after a trim the server waits until
64 MiB more than that is free. That makes 64 MiB a pace, not a bound: what
a trim cannot give back is the floor the next one starts from, and
fragmentation can raise it without limit. `leep_malloc_trims_total` and
`leep_malloc_trim_seconds` show how often it trims and how long that takes.
Set `--malloc-trim-bytes 0` to turn it off.

Measured in hour-long soaks (50 agents, 3.7 lands/s, default caches, two
arenas in each): resident memory at the end was 884 MiB without the trim
and 740 MiB with it (65 trims, 12 ms each on average, none over 100 ms);
the mean land took 18.1 and 18.0 ms. jemalloc 5, loaded with `LD_PRELOAD`
and no trim, ended at 772 MiB with a mean land of 15.4 ms (p90 under
25 ms, against under 50 ms with glibc). It is not built in: it would be a
new dependency, and one that does not build for Windows with MSVC.

### Stalls

A server that answers nothing for a while, its metrics listener included,
shows it in two clocks that tick every 100 ms: a task on the async runtime,
and a plain thread that allocates nothing and takes no lock, so neither a
blocked runtime nor a busy allocator can hold it up.
`leep_tick_lateness_seconds{clock}` is how late their ticks come; normally
under a millisecond. Each stall of 1 s or more is one WARN line, written
once it is over, and counted in `leep_stalls_total{late}`:

```text
WARN leep_server::stall: the async runtime stood still for 1.5 s while a plain thread of the process ran: no worker ran its clock (every worker held, or one held while it drove timers and sockets and the others slept) late="runtime" stall_s=1.487 runtime_late_s=1.487 thread_late_s=0.0 runtime_silent_seen_by_thread_s=1.471 resident_bytes=55484416 malloc_used_bytes=2211504 malloc_free_bytes=86352 last_malloc_info_ago_s=5.274 last_malloc_info_us=9
```

Read `late` first:

- `runtime`: the runtime was late and the plain thread was not, so the
  process ran while no worker ran the runtime's clock. Either every worker
  was held (by a task that does not yield, a blocking call, or a lock
  waited for on a worker), or a single worker was held while it was the
  one that drives timers and sockets and the others slept (below).
  `runtime_silent_seen_by_thread_s` is how long the thread saw the runtime
  miss its ticks while it lasted.
- `process`: both were late, so the process as a whole was not running:
  stopped (`SIGSTOP`, a debugger), swapped out, or the machine or VM was
  paused. A VM its host paused looks the same, and so may a suspended
  laptop; on Linux and macOS the clock the watch reads does not count time
  the machine was suspended, so a suspend to RAM shows less, or not at all.
- `thread`: only the plain thread was late; the machine gave the process
  too little CPU.

The rest is what to look at next: resident memory and what malloc holds
in use and freed at the end of the stall, and how long ago the last
`malloc_trim` and `mallinfo2` ended and how long each took (absent when
none ran yet). A trim or a `mallinfo2` that took about as long as the
stall, and ended about when it did, held malloc's locks through it. The
malloc figures and resident memory are known on Linux with glibc only, and
left out elsewhere. A stall counts from the tick that was due, so it may
have begun up to 100 ms earlier; the line comes about 300 ms after it ends,
once the other clock has had time to say whether it was late too, and the
runtime's clock keeps ticking meanwhile, so a stall that follows at once
is a line of its own. A late tick of the other clock that arrives after
the line is counted as the same stall, not as a new one; when a stopped
thread wakes that late, the line says `runtime` where it was `process`.

One held worker, of several: the clock is one task, so it is late only
when no worker runs it.

- On a quiet server, one held worker can stop everything. The worker that
  waits on timers and sockets wakes with a task, and when that task holds
  it, it wakes no other worker; while the others sleep, nobody watches
  timers or sockets until the task ends. The runtime clock is late then,
  and the line says `runtime`: with four workers and nothing else running,
  a task woken by a timer or a socket that held its worker for 3 s made
  the tick 2.94 s late in 16 trials of 16.
- On a busy server, the other workers are awake and run the clock, so one
  held worker leaves the tick on time, while what waits on that worker
  stands still: tasks queued behind it, and requests that wait for a lock
  or an answer from it. With four workers busy with other tasks and one
  held for 3 s, the tick was at most 2 ms late in 32 trials of 32.

No stall line therefore does not prove that no request waited. Tasks the
held one had just woken wait as long as the hold, since the newest of them
sits in that worker's LIFO slot, which no other worker takes, while the
runtime's clock may be on time: in a test with four workers, one held for
3 s just after it woke 8 tasks, the slowest of them waited 3,000 ms in 16
trials of 16.

The workers are watched for that, from the same plain thread, with tokio's
stable per-worker figures: whether a worker is parked, and how long it has
been busy. tokio adds a worker's busy time when it parks and at its
maintenance, every 61 polls, also when it never parks, so a busy worker
running short polls moves it many times a second, and a worker inside one
long poll cannot. A worker that stays unparked with its busy time unmoved
is held; a hold of 1 s or more is one WARN line once it ends, counted in
`leep_worker_holds_total`, and `leep_worker_held_seconds` is the longest
hold in progress:

```text
WARN leep_server::stall: worker 0 of 4 of the async runtime was held for 1.5 s: it did not park and its busy time did not move, so one task (or a few very long polls) kept it; tasks queued on it waited as long, and on a quiet server so could every timer and socket worker=0 workers=4 held_s=1.502 ended_ago_s=0.054
```

Each end of a hold is known to 100 ms. Sixty-one polls that each take
over 16 ms look the same as one, and are as much a problem. When the
thread's own tick is late by 500 ms or more, half the 1 s a hold needs,
the process may have been stopped, and figures that did not move while
the thread did not run say nothing, so a hold in progress is shortened by
that lateness: a stop long enough to make a hold on its own gives none,
and a real hold loses only the time in doubt. Less is kept: a busy
machine wakes the thread late at every tick, and on macOS a tick came 80
ms late on average and up to 150 ms over a 1.5 s hold, which with a limit
of 100 ms read 1.036 s. So a stop of the whole process shorter than 500
ms cannot be told from a hold and counts as held: a hold of 0.6 to 0.9 s
with such a stop in it can be reported, and the `thread` clock of
`leep_tick_lateness_seconds` shows the stop. A missed hold would leave a
freeze without a trace, so this is the lesser error. A machine that
wakes the thread 500 ms or more late many times during a hold still
shortens it. A worker the operating system did not run for a second
while the process ran counts as held. In a test with four workers busy with polls of
50 µs, no worker went 100 ms with its busy time unmoved, and one held for
3 s was seen held for 2.9 s.

Only the runtime's workers are watched. The derived segment passes run on a
thread of the blocking pool, where a long computation holds up no request,
so they show in neither figure.

Large CPU-bound steps of a request also run there: encoding an answer of
4,096 entries or more, parsing a changeset body of 1 MiB or more, hashing
a `PUT /v1/blobs/{hash}` body of 1 MiB or more, hashing and compressing a
large changeset, and decoding stored ones that decode to 1 MiB or more, in
parts of about 4 MiB. They share one set of permits, half the cores and at
least one, held only while a step runs (`leep_core::cpu_step`); smaller
steps run on the worker and never wait for a permit. A step a land may be
waiting on while its batch holds the ref (hashing, compressing or decoding
a changeset) waits at most 50 ms for a permit and then runs without one,
so a land never queues behind other requests' large bodies for long.
Three-way merges of large texts have a set of their own, also half the
cores, and rename detection its own quarter. Other blocking work takes no
permit: `POST /v1/blobs/upload` hashes its batch, large answers are
compressed, and the file blob store reads and writes. A listing or diff
gives its worker back every 98,304 steps (names compared or returned), so
a page of 10,000 entries in ordinary directories never yields and a walk
without a limit over a large tree does about every 20 ms; runs of small
merges give it back every 256 KiB of text merged.

A line is written by the runtime once a stall or a hold is over, so a
runtime that never comes back writes none, and a hold that never ends
gives none either: a server held for good, or killed while it stood
still, leaves nothing here. When the held worker is the one that runs the
runtime's clock, `leep_worker_held_seconds` also stays at the last value
it was set to. An outside check finds those: probe `/v1/health` (it is
answered by the runtime) from another host or the supervisor, and alert
or restart when it stops answering. The watch
costs about 1 ms of CPU a second (0.1% of one core): an idle release
server used 720 and 800 ms of CPU in 120 s with it, 620 and 620 ms without.
Under load (8 clients reading `/v1/refs` for 30 s) no difference showed:
305 and 316 µs of CPU per request with it, 330 and 327 without. That was
measured before the watch on the workers, which adds two atomic loads per
worker to each tick of the thread.

- **Pool.** A request or derivation job holds at most one connection at a
  time. Raise the pool with `--derive-jobs` or `rederive --jobs` past 16 on
  a machine with the cores for it. Every server and tool has its own pool,
  so keep the sum of all pools under Postgres's `max_connections` (100 by
  default) less what other clients need. A pool that is too small makes
  requests wait. They do not fail unless they wait past sqlx's 30 s acquire
  timeout. A search opens directories ahead of its walk, two reads each, so
  searches together are capped by the server's `--search-pool-permits`
  (default a quarter of the pool): they hold at most half of it, and lands
  and ref reads keep the rest (see
  [Expensive read limits](#expensive-read-limits)).
- **Land reserve.** The leader of a ref's land batch, which every land on
  the ref waits for, draws on a pool of its own, `--meta-land-pool-size`
  connections beyond `--meta-pool-size` (default an eighth of it, at least
  4; ADR 0067). Without it, a burst of creates and reads that held the
  whole pool queued the leader's ref reads, fence reads and ref move
  behind them: at 1,024 agents with a pool of 32, sqlx logged acquires
  slower than 2 s and the mean `leep_land_lock_wait_seconds` rose from
  22 ms to 4-7 s. Count the reserve in the sum against `max_connections`
  (a server with defaults opens at most 16 + 4 + 2 lease connections).
  `0` returns to one shared pool. `leep_meta_pool_connections` shows how
  full each pool is.
- **Warm floor.** A server opens `--meta-pool-min` connections of the
  data pool and of the land reserve, and one of the index and lease pools,
  before it binds its listener, and keeps them open while idle (ADR 0084).
  Without them a fresh server's first log spent about 10-15 ms connecting,
  and so did the first request after 10 quiet minutes (sqlx closes idle
  connections). These connections are held all the time, not only under
  load: with defaults a server holds 10 of its 26 at all times, so N
  servers hold 10 N even when idle. The maxima above still bound the sum
  against `max_connections`; lower the floor (or set `0`) where many
  servers share a small database. Startup waits at most 10 s for the
  floor: past that, or if a connection fails, the server logs `could not
  open the pool's warm floor` or `... took too long` and starts anyway,
  and a background keeper tops the floor up every 30 s. A database that
  cannot be reached at all still fails the start as before: the first
  connection is retried for sqlx's 30 s acquire timeout, then the server
  exits with `opening meta store`. A server
  ready on `GET /v1/ready` has therefore opened its floor or logged why
  not; `leep_meta_pool_connections` shows each pool's idle connections
  from startup on.
- **Index reserve.** The warmer's loops (and the tasks their derivations
  spawn) draw on a pool of their own, `--meta-index-pool-size`
  connections (default a sixteenth of `--meta-pool-size`, at least 4;
  ADR 0073). Without it, a lagging index fed itself: path logs and blames
  scanning past the lag filled the shared pool, the warmer queued behind
  them, and in a 2,000-agent swarm on a pool of 32 one history pass ran
  326 s while lag sat near 3,650. Count this reserve in the sum too (a
  warming server with defaults opens at most 16 + 4 + 4 + 2). `0` puts
  the warmer back on the shared pool.
- **Statement bound.** sqlx sends Postgres no cancel request when a query's
  future is dropped, which is what `--request-timeout` does to a request that
  runs too long: the request answers 408 but its statement runs on in the
  database, holding a pool connection, locks and CPU, until it ends. The
  server therefore sets `statement_timeout` on its data connections to
  `--meta-statement-timeout` (default `--request-timeout` plus 5 s; `0` turns
  it off), so Postgres cancels such a statement within that bound. The margin
  lets the request's own timeout fire first. Lease connections (renewals must
  not be cancelled under load) and migrations are not bounded, and the
  command-line tools (`gc`, `backup`, `repair`, ...) set no bound. The server
  also uses the data pool for background index warming, whose statements are
  batches of milliseconds to seconds. A statement that hits the bound fails
  with `canceling statement due to statement timeout` in the ERROR log; if a
  legitimate one does, raise the flag rather than turning it off.
- **Plans.** The server sets `plan_cache_mode = force_custom_plan` on every
  connection it opens. Left alone, Postgres may keep one generic plan for a
  statement after five runs, and a plan made while a table was small reads
  all of it as it grows. The server's setting wins over one made with
  `ALTER ROLE` or `ALTER DATABASE`. To choose yourself, set it in the
  `--meta` URL: `?options=-c%20plan_cache_mode%3Dauto`. PgBouncer refuses a
  connection with `options` unless its `ignore_startup_parameters` names
  them, and then drops them.
- **Derive caches.** Every cache gets its default share of the budget
  times `budget / 516 MiB`. More helps derivation of very wide histories
  and filtered logs over long ranges: `history-tree-v4` derivation re-reads
  hot directory nodes, and `log-filter-v1` merge walks reuse fingerprints.
  Search keeps the `tree-trigrams-v2` rows it reads from the store, and the
  `tree-trigrams-keyframe-v2` rows their patches are on (64 MiB by default,
  about 1,000 dense filters), so repeated searches stop moving the upper
  directories' filters out of the metadata store each time.
  Less suits small containers. A small budget changes no answer, only how
  often rows are read again. RSS also holds the blob cache, request
  buffers and the derivation working set.

### Blob upload syncs

A blob upload to a filesystem store (`file://` or a path) writes a temp file
and renames it into place only once its bytes are durable. Since ADR 0076
uploads that arrive together share that sync (group commit): an upload
with others in flight waits up to `--blob-fsync-window` for more, then the
batch is made durable by one `syncfs` of the blob file system (Linux 5.8
and later; elsewhere one fsync per file) and renamed. An upload with
nothing else in flight is synced on its own at once, so a quiet server
waits for nothing.

| Flag / env | Default | What it does |
|---|---|---|
| `--blob-fsync-window D` / `LEEP_BLOB_FSYNC_WINDOW` | `2ms` | How long an upload with company waits for others to share its sync with; at most `100ms`. `0` syncs each upload's file on its own, as before. |

A `syncfs` writes back every dirty file on the file system, not only the
blobs. Keep the blob directory on a file system of its own, not the one
that holds a Postgres or SQLite data directory: otherwise each shared sync
also waits for the database's unsynced writes. If it cannot be separated
and upload latency (`leep_http_request_duration_seconds`, `method="PUT"`,
`route="/v1/blobs/{hash}"`) rises, set `--blob-fsync-window 0`. A writeback error
anywhere on that file system fails the uploads whose batch saw it; clients
retry them.

### Sizing Postgres memory

A cold blame or long log walks the metadata of many changesets with
thousands of dependent reads. While the database fits in memory those reads
are cheap; once it does not, they can go to disk. History depth sets the
database size, so size memory from it.

**What grows.** On the synthetic history of
[PERFORMANCE.md](PERFORMANCE.md#one-million-changesets-of-history), Postgres
grew about 2.4 KB per changeset before any index was derived (243 MB at
100,000 changesets, 2.43 GB at 1,000,000), and the warmed indexes (history,
log filter) added about 1.8 KB more (4.19 GB at 1,000,000). Plan for about
4.2 KB a changeset once indexes are warm. Real histories differ (merges,
larger changes, more files), so measure yours rather than trust the ratio.
Blobs are not in Postgres; they use the blob store or volume.

**What it costs.** A cold blame of a hot file (8,000 to 10,000 changers) on
a 4-core, 8 GB box with `shared_buffers=1GB`:

| History | Database | Cold blame of a hot file |
|---|---|---|
| 200,000 changesets | 0.5 GB, all in `shared_buffers` | 4.6-5.3 s |
| 1,000,000 changesets | 4.2 GB against 1 GB of buffers | 43-61 s |

Reads through an index (`last-change`, `log` with a path, `diff`, `log` 100)
stayed in milliseconds at a million changesets; the blame's walk over many
versions is what falls off. The two runs also differ in depth and in how
they were made (the 1M run dropped the page cache before each start), so
the table shows the size of the effect, not a clean per-GB cost.

**Rule of thumb.** Give Postgres enough memory that the database you expect
to serve, indexes included, fits in `shared_buffers` plus the operating
system's page cache, and set `effective_cache_size` to roughly that sum.
The measurements support only the ends: a database that fit in
`shared_buffers` was fast, and 4.2 GB against 1 GB with a dropped page cache
was not. They do not show how much less than the whole database is enough.
When `leep-server` shares the host, leave room for it (1.0-1.8 GB RSS in the
million-changeset runs, plus `--cache-bytes`).

**Checking.** Compare the database with memory, then look at the hit ratio:

```sql
SELECT pg_size_pretty(pg_database_size(current_database()));
SHOW shared_buffers;

-- Buffer hit ratio since statistics were last reset
SELECT round(100.0 * blks_hit / nullif(blks_hit + blks_read, 0), 2) AS hit_pct
  FROM pg_stat_database WHERE datname = current_database();
```

`blks_read` counts reads that missed `shared_buffers`; the page cache may
still serve them, so a low ratio alone does not prove disk reads. The totals
include history from before a problem began: read them twice a few minutes
apart under load and use the difference. `pg_statio_user_tables` gives the
same counters per table (`heap_blks_*`, `idx_blks_*`).

**Symptom.** Cold blames and long logs many times slower than a repeat of
the same request, on a database much larger than `shared_buffers`, with a
hit ratio that drops while they run. A blame cut off by `--request-timeout`
keeps no progress, so it can time out on every retry (PERFORMANCE.md, "One
million changesets of history"). Add memory or raise `shared_buffers`
(Postgres restarts to apply it, and its buffers start empty again), or raise
`--request-timeout` for a one-off blame.

## Indexing a large history

After importing a long history (`leep-git import`, a restore without
derived rows, or a `repair drop`), the lazily derived indexes
(`history-tree-v4` for path history and blame, `log-filter-v1` for filtered
logs) are missing for every changeset. The warmer derives them in the
background (ADR 0028), and since ADR 0050 every derivation of a missing range
uses several cores: changesets whose parents are done derive side by side,
`--derive-jobs` at a time (`LEEP_DERIVE_JOBS`, default the cores up to 8).
To build them before sending traffic, or on a machine of its own, run:

```sh
leep-server repair rederive --kind history-tree-v4 log-filter-v1 --missing --jobs 16
```

- `--missing` derives only rows that are absent and never reads stored
  ones again, so the command can be stopped (Ctrl-C, a reboot, `kill -9`)
  and run again: it resumes where it was. Rows reach the database in
  windows of 256 changesets, always after their parents' rows, so a stop
  loses at most the windows in flight. Without `--missing`, `rederive`
  recomputes and compares every stored row too, which is what repairing
  damaged rows needs and costs a full pass however much is already there.
- `--jobs N`: changesets derived at once. The work is CPU-bound in the
  `leep-server` process, so use about the cores the machine can spare;
  with Postgres on another host a little more (1.5 to 2 times the cores)
  hides round trips. Each job may hold a Postgres connection at a time and
  the pool has 16 (`--meta-pool-size`), so more jobs than connections gains
  nothing; see [Connection pool and caches](#connection-pool-and-caches). Memory stays near
  that of one job (a few hundred MB on Linux-sized histories); the
  history-row and tree caches are shared.
- Run `ANALYZE changesets, refs, derived;` first if the import did not (see
  the next section).
- Rows are byte-identical whatever `--jobs` is, and identical to what a
  server's warmer or a query derives, so servers may keep running and
  warming beside it.
- `--dry-run` runs one changeset at a time.

`rederive` prints the rows derived so far every five seconds. On a server,
the rate of `leep_derive_total{kind}` is the warmer's derivation speed.

**Keeping blames current (ADR 0083).** Every server also runs a blame
warmer (unless `--warm-blame-paths 0`, `LEEP_WARM_BLAME_PATHS`, or
`--warm-interval 0`), in every `--indexing` mode. It tracks the files this
server answered blames for (at most `--warm-blame-paths`, default 1,024,
each for 30 minutes after its last blame) and, every `--warm-interval`,
extends each tracked file's cached blame to every landed changeset that
wrote it, with one line diff, so the next blame of a hot file at a new
head is a few reads instead of a walk and a diff per change since the last
one. It reads the path-history index only where it is already derived,
never derives, works at most 200 ms a pass, and takes a `blame` read
permit for each pass with work (none free: it waits,
`leep_warm_blame_shed_total`). It writes one `blame-v3` row per land per
tracked file the land wrote, about the size of the file. Set
`--warm-blame-paths 0` to turn it off; blames then behave as before.

**Blame limits (ADR 0065).** A blame compares versions of a file of at most
`--blame-max-bytes` (`LEEP_BLAME_MAX_BYTES`, default 67108864, 64 MiB) and
`--blame-max-lines` (`LEEP_BLAME_MAX_LINES`, default 1048576), a version
exactly at them included. A blame of a file past them is refused with 400,
naming the file, its size or lines and the limit, unless its complete blame
is already cached. A version past them further down the file's history is
not compared: its lines stay credited to the version made from it, the
answer carries `cut` with reason `too_large`, and it is not cached. The
blame warmer skips such versions too.

**Blame memory (ADR 0065).** `--blame-memory` (`LEEP_BLAME_MEMORY`,
default 1073741824, 1 GiB; `0` turns it off) bounds what large blame
replays hold together. A replay estimated above 16 MiB reserves its
estimate for its run; smaller ones take nothing. Either way its diffs run
in groups that fit what it was allowed, so older versions with far shorter
lines than the blamed one cost the diffs time rather than memory; the
credits and merge accumulators a replay holds can still pass its estimate
for such versions, by at most 8 and 12 bytes a line (ADR 0065). A detached blame with no
room waits, giving its `blame` read permit back while it does; an inline
one, a line-log page and the warmer do not wait: the first two are refused
with the class's 503, the warmer skips, asking before it reads either
text. A file the warmer skips stays cold on that ref until somebody blames
it again, as after any skip, since the next version has no row to extend:
a budget that is often full costs those files their warm blames. A wait ends with 503 when nobody waits for the blame any more or the
server stops. `verify` recomputes one blame at a time in its own process
and without a budget, bounded by the limits and the windows; if it ever
runs inside the server, it needs the budget and must not queue in front of
requests. Watch
`leep_blame_memory_reserved_bytes` against `leep_blame_memory_budget_bytes`
and `leep_blame_memory_waits_total`; refusals count in
`leep_read_class_shed_total{class="blame"}`. Raise the budget on a host
with memory to spare when waits or refusals climb while the process is
well under its memory; lower it when large blames push the process near
its limit.

**The warmer with several servers.** In `--indexing local` (the default)
every server runs a warmer: it reads the ref log every `--warm-interval`
(`LEEP_WARM_INTERVAL`, default 250 ms) and lists every ref every 5 s, and
with N servers on one metadata store each moved head is derived N times.
Use index leases instead (ADR 0058):

| Mode (`--indexing`, `LEEP_INDEXING`) | Warms | Queries |
|---|---|---|
| `local` (default) | every group, on this server | derive what they miss, as before |
| `lease` | the groups whose lease it holds (`--index-kinds`, default all) | bounded while a lease lives |
| `off` | nothing | bounded while a lease lives |

- **Leases** are rows of the `leases` table in scope `index`, one per group
  (`history-tree-v4`, `log-filter-v1`, `tree-trigrams-v2`). Candidates take a
  free lease on their 3 s renewal tick, never a live one, and release on
  shutdown; a killed holder's lease is taken 6 s after its last renewal.
  They need Postgres or SQLite (SQLite: one process, which holds every
  lease). `leep_index_lease_held` shows who holds what; the lease row's
  `address` is the holder's `--advertise-url`.
- **Bounded queries.** In `lease` and `off` modes, while a lease lives, path
  logs, last-change, blame, filtered logs and search never derive. They scan
  what is missing up to `--query-scan-budget` (1,024 changesets),
  `--blame-scan-budget` (128 first-parent steps), `--search-scan-budget`
  (512 files) and `--search-scan-bytes` (16 MiB), with the same answers as
  a fully indexed store. A search also stops, before fetching anything,
  once the directories without filters it has read hold more than 8 times
  those budgets (plus 256 files and 16 MiB), so an over-budget search of a
  cold tree does not first read the whole tree. Further behind, clients sending `Leep-Indexing:
  retry` (the CLI) get 503 with `Retry-After`, `stale-ok` (MCP) an older
  answer, and requests without the header wait up to `--index-wait` (10 s,
  at most `--index-waiters` of them at once, 64; a search gives its
  read-class permit to others while it waits), then scan `--legacy-scan-factor`
  (8) times the budgets, then get the 503. With no live lease for a group,
  queries derive inline (`leep_query_inline_derive_total`).
- **Rollout.** Run `leep-server upgrade-index --yes` (it backfills
  `last_merge-v1` too), switch the servers that should build indexes to
  `lease`, then the query-only servers to `off`. Servers still in `local`
  keep warming meanwhile, which costs duplicate work only. To back out,
  return to `local`; leases expire in 15 s.
- **Balancers** must not count a 503 that carries a `Leep-Indexing` or a
  `Leep-Refused` header against a backend or retry it elsewhere: a balancer
  that pulled a shedding server out of rotation would push its load onto the
  others, which then shed too. See
  [RUNBOOKS.md](RUNBOOKS.md#leepindexinganswershigh) and
  [RUNBOOKS.md](RUNBOOKS.md#leepreadsshedding).
- **Tools that delete or rebuild rows.** `repair drop`, `repair rederive
  --missing` and `upgrade-index --yes` take the index leases of the groups
  they touch, refuse when a live server holds one (stop it, set it to `off`,
  or pass `--ignore-lease`, which allows duplicate work and is refused for
  `repair drop` and `upgrade-index --drop-first`, where it would allow the
  race the fence prevents), wait
  `--index-fence` (60 s; the 6 s stale time plus more than the longest
  staged write) before touching rows, so a former holder's late write lands
  first. They keep the leases while they run, so no server warms meanwhile,
  and a drop checks them once more right before it deletes.
  Servers in `local` mode take no leases: a drop of a current kind still
  needs them stopped, or not deriving that kind.
- **A drop of search kinds and the search retention.** The search row
  retention derives directory filters and blob rows under its own lease
  (in every `--indexing` mode), so `repair drop` of a search kind also
  takes that lease, first, and waits out what is left of `--index-fence`
  after it if any server ever held it. A released lease keeps its row, so
  once any retention pass has run, every drop of a search kind waits the
  full `--index-fence` (60 s by default). It is refused, with exit code 2,
  while a retention pass runs ("a search retention pass is running ...")
  or another drop holds the lease ("another repair drop holds the search
  retention lease ..."). A pass holds the lease for its whole run, rests
  included, and a server's first pass on a large store can take a long
  time; `--ignore-lease` does not override this (it is refused with
  `repair drop`). Run the drop again once the pass ends; to keep passes
  away for longer, restart the servers with `--search-retention off` (a
  pass stopped part way leaves the lease live for up to 60 s). No pass runs while the
  drop holds it, and the drop gives it back as soon as it ends, refused or
  failed included. Run the drop with a `leep-server` binary at least as
  new as the servers': an older one does not take the search retention's
  lease, so a pass could race it.

## Bulk loads and planner statistics (Postgres)

Postgres plans from statistics that autovacuum refreshes after a share of a
table changes. Migration 2 lowers that share for `derived` (1% plus 10,000
rows) and `changesets` (2% plus 10,000), and `leep-git import` and
`leep-server restore` run `ANALYZE` on the metadata tables when they finish
(ADR 0042). After loading by any other means (`pg_restore`, bulk SQL, copying
rows between databases), run `ANALYZE changesets, refs, derived, ref_log;`
before serving traffic or deriving indexes. A sign of stale statistics is
Postgres busy with few requests in flight while `pg_stat_user_tables` shows
`n_mod_since_analyze` close to `n_live_tup` for `derived`.

## Blob garbage collection

Abandoned uploads and failed commits leave unreferenced blobs. `leep-server
gc` reclaims them while servers keep running (ADR 0008, ADR 0012). It uses the
same `--meta` and `--blobs` as the server, talks to the stores directly, and
needs no downtime.

```sh
leep-server gc --dry-run                     # what would be condemned; writes nothing
leep-server gc                               # condemn, wait --fence, collect
leep-server gc condemn                       # phase one only
leep-server gc collect --fence 15m           # phase two only
leep-server gc --full --backups /backups/leep   # walk all of history; needs --backups DIR or --backup-fence
```

How it works: **condemn** marks every unreferenced blob older than `--grace`
(default 24h); a condemned blob is reported missing to clients, which upload it
again if they need it. After `--fence` (default 15m) **collect** marks again and
deletes the blobs that are still condemned. Collect acts only on condemnations
at least `--fence` old, so the two phases can run as separate cron jobs or
processes. A crashed run is safe: rerun it.

GC deletes only unreferenced blobs, so it does not keep a filesystem store's
file count down: live loose objects stay one file each until `leep-server
repack` packs them. Schedule both ([Packing blobs](#packing-blobs)).

The fence must exceed the servers' `--request-timeout` plus, on Postgres, their
`--meta-statement-timeout` (default the request timeout plus 5 s) plus clock
skew (ADR 0012): with the defaults, 5m + 5m 5s + skew, under 15m. `gc` checks
the `--request-timeout` and `--meta-statement-timeout` it is given (or their
`LEEP_` variables, so run it with the servers' environment) and logs a WARN
when the fence is too short. If you raise `--request-timeout`, raise
`--fence` with it, or set a short `--meta-statement-timeout` such as `30s`.

Marking is incremental (ADR 0033): each run records what it marked and the
next one walks only changesets stored since, so a run costs a listing of
changesets and blobs plus the new history, not a walk of all of it. The
first run after an upgrade walks everything once. Since ADR 0103 the record
is a few sorted segments of 32-byte hashes in the blob store (blobs whose
bytes start with `leep:gc-mark-segment-v1`, which uploads cannot write;
merged geometrically, packed and backed up like any blob) named by one
`gc-mark-segments-v1` row, instead of one `gc-mark-v1` row per object: 32
bytes a mark instead of about 167 on Postgres. A run loads the segments into
memory (32 bytes a mark), and no segment is merged past 4 Mi marks
(128 MiB), so a large store keeps a few capped segments. The report's
`mark segments` counts them; merged
ones are collected like orphans a grace and a fence later (`retired mark
segments condemned`/`deleted`, not counted with the blobs). A lost or
damaged segment (one the store reports corrupt included; the run logs a
warning) only makes the next run walk more, and `verify` notes or reports
it. A transient read error stops the run instead, keeping the record.

**Retiring the `gc-mark-v1` rows of an upgraded store.** A store GC'd before
ADR 0103 keeps its rows, and new binaries still trust them (and never write
new ones). Once every server, importer and cron job runs this release or a
later one, run once, beside running servers:

```sh
leep-server --meta "$META" --blobs "$BLOBS" gc --retire-mark-rows
```

It copies the rows into one segment, records the store feature
`gc-mark-segments`, then deletes the rows in bounded steps, printing
progress. **This is the one-way point:** from then on every binary older
than this release refuses the store (see [Format features](#format-features)),
so a rollback means restoring a backup from before it. Before it, rolling
back is free: an older `gc` ignores the segments (and collects them as
orphans; the next new run walks more). Killed part way, run it again; it
skips the import once done. On Postgres the space comes back after
autovacuum (or `VACUUM`).

The import holds the `gc` lease, and needs a metadata store with leases
(every backend has them; it refuses otherwise). **Precondition: nothing
writes `gc-mark-v1` rows while it runs**, that is no `leep-server gc` (cron
job, importer) from before this release: such a binary neither takes the
lease nor knows the manifest, and rows it adds after the import are not in
the imported segment. Stop or upgrade those first. A `gc` of this release
that loses its lease to the import cannot undo it: every write of the
mark manifest is a compare-and-swap from what the writer read, so a stale
run fails with `conflict` and stops before it condemns or deletes
anything. Run it again.

`gc --full`, and a run that finds the manifest damaged, replace the record
with segments of their own that do not rest on the rows. From then on the
rows no longer count, but they stay stored, **dead weight until
`gc --retire-mark-rows` deletes them** (its import then finds the rows
already retired and goes straight to the feature and the delete). A full
run names its segments only at its end: killed part way, it leaves the old
record whole and orphan segments that later runs collect. The
report's `changesets walked` and `referenced blobs and trees marked by this
run` show the walk; `referenced blobs marked by earlier runs` the rest.
Moving, deleting or recreating refs and tags never needs a full walk, because
GC keeps whatever any stored changeset references. `--full` ignores the record,
walks everything and rewrites it. It is never needed for safety; it costs a
walk of all of history (about 10 s per phase per 20,000 commits on Postgres,
see `docs/PERFORMANCE.md`), and because it reads every tree node again it also
fails loudly on a tree node lost from the store, which `verify` reports too.
`repair drop` refuses `gc-mark-v1` and `gc-mark-segments-v1`: dropping part
of the rows could let a collect delete a referenced blob, and the manifest
says whether the rows still count. On a loose filesystem store the blob
listing then dominates a run (about 40 us per loose object); `repack` makes it
about 7 us per object.

Choosing durations:

| Setting | Must exceed | Default |
|---|---|---|
| `--fence` (gc) | the servers' `--request-timeout` plus `--meta-statement-timeout` (Postgres) plus clock skew between hosts plus a margin; and the longest a delete already sent can still take effect (below) | 15m |
| `--request-timeout` (server, `LEEP_REQUEST_TIMEOUT`) | the longest legitimate request, for example a large blob upload on a slow link | 5m |
| `--grace` (gc) | the time a client takes from upload to commit, and the request timeout; and 1h, the longest a derived segment filter round holds a stored blob before its manifest names it (ADR 0109), with a margin: `gc` warns under 2h, safe then only while no server runs derived segment passes | 24h |

If you raise `--request-timeout`, raise `--fence` with it. `--request-timeout
0` removes the bound the fence relies on; GC is then not safe beside servers.
`gc` refuses `--fence 0` unless `--unsafe-no-fence` is given, which is only
valid with every server stopped.

**A gc that is killed or stalls inside a delete.** A run that cannot renew its
lease for 50 s stops where it is, whatever the store's own timeouts and
retries. A request it had already sent can still take effect. So the next
`gc` that finds an unsettled delete waits one `--fence`, counted from when it
took the lease, before it settles it, and says so in its log; expect such a
run to take that much longer. Until then writers are answered 409 after a 30 s
wait: uploads of the content, and for `gc --unreachable` every create, land and
ref move that names a changeset of the interrupted batch. A `gc condemn` (or
`--condemn-only`) in between does not end that; only a collect does. To end it
sooner, run the collect by hand.

- *Clocks.* On Postgres the database's clock decides when a lease has lapsed
  (with SQLite, the host's). A run judges its own lease, and that wait, by its
  own monotonic clock. Clocks of two hosts are never compared, so their skew
  does not matter here.
- *What is left exposed.* A delete that takes effect more than a fence after
  the next run started: a disk call hung that long, or a bucket that applies a
  request that late (S3 refuses one signed over 15 minutes ago, so keep the
  default fence or a longer one). And a gc host that is suspended in the middle
  of a delete and resumed after another gc finished: its clock stood still, so
  it can send requests until its next renewal, at most 10 s. Don't suspend or
  snapshot a host while gc runs on it.

Run one GC at a time. A cron job such as
`17 3 * * *  flock -n /var/lib/leep/gc.lock  leep-cron gc leep-env leep-server gc`
works (the `leep-cron` wrapper writes the success time `LeepGcStale` reads,
[Cron wrappers](RUNBOOKS.md#cron-wrappers)), in the server user's crontab (see [Packing blobs](#packing-blobs) for
the whole crontab and
[DEPLOY.md](DEPLOY.md#subcommands-and-a-first-client) for `leep-env`); to
avoid a long-lived process use `17 3 * * *  leep-env leep-server gc condemn`
and `47 3 * * *  leep-env leep-server gc collect`. The report counts blobs condemned, rescued (by an
upload, by a changeset that referenced them during the fence, or by a newer
write) and deleted. After a collect, a clients' dedup check on a deleted blob
answers "missing" and the client uploads it.

Condemn also deletes the `blob-claim-v1` rows it no longer honours: every
upload and every "present" answer writes one, so without pruning they
grow with every blob ever stored. A claim older than `--grace` plus
`--fence` is deleted (`expired claims pruned` in the report; none in a
dry run), and the rows left are those of blobs uploaded or checked within
that window. A claim an upload rewrites while the prune runs keeps its new
time; rows that do not decode are kept and reported by `verify`. On
Postgres the space comes back after autovacuum. A one-off run with a
shorter `--grace` than the usual one prunes more, so the next normal run
may condemn a blob a client was recently told exists; that client gets
"missing blob" and uploads it again. Nothing a changeset references is
ever lost (ADR 0012, "Pruning claims").

Signals: a burst of 400 "missing blob" right after a condemn is normal (clients
retry by re-uploading); 409 on `PUT /v1/blobs/{hash}` means a collect was
killed mid-delete of that blob, so run `leep-server gc collect` again. That
run waits up to one `--fence` before it settles the delete, since the killed
run's last request may still be on its way; until then uploads of the blob keep
getting 409. A 408 means a request exceeded `--request-timeout`.

Upgrade note: servers built before ADR 0012 ignore condemnations. Upgrade every
server before the first `condemn`.

### Sizing what unreachable changesets cost

Until the changeset sweep runs, originals of rebased lands, abandoned work
and `leep sync` snapshots stay forever. ADR 0059 collects them; see
[Changeset garbage collection](#changeset-garbage-collection). To measure
what it would reclaim on a store, run the read-only count:

```sh
nice -n 19 leep-server --meta-pool-size 4 --meta "$LEEP_META" --blobs "$LEEP_BLOBS" \
  gc --dry-run --unreachable --grace 0 --ref-log-retention 0
```

It writes nothing. Postgres sessions refuse writes
(`default_transaction_read_only`), and SQLite opens with `mode=ro`; a
`--meta` URL that already sets `options=` or `mode=` is refused. It
reports:

- the unreachable changesets by age and kind;
- the changesets and per-changeset rows older than `--grace`, with their
  logical bytes;
- the tree nodes and contents only those changesets introduced;
- the store's logical sizes (rows and bytes per derived kind, changesets,
  ref log, refs);
- per land, side by side: write-path bytes, index bytes and reclaimable
  bytes. All are logical; the physical database size is printed apart and
  runs 2.5 to 3.5 times larger on Postgres.

A second column shows what keeping the ref log only `--ref-log-retention`
would add, for a later decision. Use `--grace 0` on a store whose lands
are all recent. Ages come from when the store first stored each changeset
(`changesets.stored_at`, schema v7), never from the client's timestamp; a
changeset stored before migration 0007 counts as stored when it was
applied. The count needs a v7 schema: run `leep-server migrate` first.

Tree counts are an upper bound. `--exact-trees` makes them exact, in both
columns, by walking every reachable tree, which costs as much as
`gc --full`. It also prints the live tree nodes and contents per land: the
blob store's growth, beside what `gc --full` would free after a sweep. **Do not use it
on a small host beside live servers, such as the 2-core VPS.** Memory is
about 60 bytes per changeset, plus one hash per live object with
`--exact-trees`.

## Changeset garbage collection

ADR 0059 deletes changesets that nothing reaches: refs, every ref log entry,
the landed-copy scan window of every head, attestations, git mirror maps,
and anything stored less than `--changeset-grace` ago, with its ancestry.
It uses the condemn, fence and collect protocol blob GC uses. **It is off
by default.** Turn it on only after the gate of ADR 0059 section 11 has
passed, on staging first.

**Before the first condemnation,** upgrade every server, importer and tool
that writes to the store to a release that lists `changeset-rescue` in
`GET /v1/ready`. An older one neither rescues nor re-checks, as servers
from before ADR 0012 did for blobs. `gc --unreachable` asks every live
lease holder and refuses if one answers without it. It cannot ask a server
that holds no lease, so this step is the guarantee.

**Run it** with the servers' environment (their `--request-timeout` and
`--meta-statement-timeout`), from cron through the
[wrapper](RUNBOOKS.md#cron-wrappers):

```sh
leep-server gc --unreachable --dry-run --grace 0      # what it would delete, read-only
leep-server gc --unreachable --condemn-only           # cron, e.g. 02:13
leep-server gc --unreachable --collect-only \
  --metrics-file /var/lib/node_exporter/textfile/leep_gc_sweep.prom   # cron, at least --fence later
```

```cron
# `sudo crontab -u leep -e`
PATH=/usr/local/bin:/usr/bin:/bin
13 2 * * *  flock -n /var/lib/leep/gc.lock  leep-cron gc_unreachable_condemn leep-env leep-server gc --unreachable --condemn-only
43 2 * * *  flock -n /var/lib/leep/gc.lock  leep-cron gc_unreachable_collect leep-env leep-server gc --unreachable --collect-only --metrics-file /var/lib/node_exporter/textfile/leep_gc_sweep.prom
```

Each job has its own wrapper name, so each has its own file
(`leep_gc_unreachable_condemn.prom`, `leep_gc_unreachable_collect.prom`)
with when it last ran and succeeded and its exit code.
[LeepUnreachableGcStale](RUNBOOKS.md#leepunreachablegcstale) reads both,
each on its own: under one name, a condemn that succeeds every night refreshed
the last success that a collect failing every night left alone. The sweep's
metrics file must not be one of the wrapper's files.

**A crontab that runs both jobs as `gc_unreachable`**, as these lines did
before, is not protected from that masking until it is changed: a condemn
that succeeds keeps the shared name fresh. Change it to the lines above,
then, once the new collect has succeeded (its
`leep_gc_unreachable_collect_last_success_timestamp_seconds` line is in
`leep_gc_unreachable_collect.prom`), delete the old file from the wrapper's
text-file directory (`LEEP_TEXTFILE_DIR`, by default
`/var/lib/node_exporter/textfile`):
`rm /var/lib/node_exporter/textfile/leep_gc_unreachable.prom`. The rule falls
back to the old name only where the collect's series is missing, so the
old file left on disk hides nothing while the collect writes its own, but
it would answer for the collect if that file went missing, and its exit
code would stay reported.

Defaults: `--changeset-grace 7d`, `--fence 15m`, `--batch 500`,
`--rate 500` (changesets deleted a second), `--max-delete 100000` (the rest
waits for the next run), `--index-fence 60s` and
`--tombstone-retention 7d`. Without `--condemn-only` or `--collect-only` it
condemns, waits `--fence` and collects.

- **One GC at a time.** Blob GC and both sweep phases hold the store-wide
  `gc` lease. A second one refuses with "another garbage collection is
  running (job, holder, seconds left)". A killed run's lease lapses after
  60 s, so the next run may be refused once.
- **The fence is checked.** `gc` refuses a `--fence` that does not exceed
  the longest a writer can act on what it read: request timeout plus
  statement timeout plus the flag's 10 s, a land batch's 60 s plus the 60 s
  its ref move may take plus one statement, and the index fence, plus a
  minute of skew. Blob GC checks the first term. `--unsafe-fence` and
  `--unsafe-no-fence` both skip this check, and are only safe while no server
  runs with those bounds. `--fence 0` needs `--unsafe-no-fence`;
  `--unsafe-fence` does not allow it.
- **What it deletes:**
  - the changesets, with their `root_tree`, `generation`, `skiplist`,
    `last_merge-v1`, `gc-mark-v1`, `rebased-origin-v1`, `history-tree-v4`
    and `log-filter-v1` rows, one transaction per batch, children first;
  - later, rows written for them after the delete.

  Never deleted: ref log entries, signatures, reviews, mirror maps, and
  content-keyed index rows. `blame` rows of deleted changesets leak; each
  collect prints an estimate, and `repair drop --kind blame-v3` clears them.
- **Tree nodes and contents** of deleted changesets are freed by blob GC.
  - `gc --full` frees all of them. It needs `--backups DIR` (it derives
    the fence from your sealed backups: three times the longest of the
    last 30 days, at least an hour) or `--backup-fence`.
  - An incremental `gc` frees those no earlier mark recorded.
  - Give every blob GC the backup fence. Either mark then keeps the trees
    of changesets deleted within it, for a backup still copying them.
  - `gc` refuses a `--backup-fence` longer than `--tombstone-retention`
    (default 7d): tombstones are dropped after the retention. Give both
    jobs the same retention.
- **Half a git map.** An import writes two rows per commit:
  `git-to-leep-v1`, by which later imports skip it, and `leep-to-git-v1`,
  which keeps its changeset from being swept. Early versions wrote them one
  after the other, so an import killed in between could leave only the first.
  Such a changeset can be swept if nothing else names it. Nothing has to be
  done: the next import that reaches the commit writes the missing row, or
  imports the commit again if the changeset is gone. `verify` does not report
  these. To list the half-mapped changesets that are still stored, on
  Postgres:

  ```sql
  SELECT encode(g.value, 'hex') FROM derived g
  LEFT JOIN derived l ON l.kind = 'leep-to-git-v1' AND l.key = g.value
  WHERE g.kind = 'git-to-leep-v1' AND l.key IS NULL
    AND EXISTS (SELECT 1 FROM changesets c WHERE c.id = g.value);
  ```

  On SQLite, use `hex(g.value)`. The query reads every map row. Some of the
  changesets it lists are safe already: a sweep keeps one that a wholly
  mapped descendant, a ref or anything else reaches. Without the last line
  it also lists half maps whose changeset was swept; the `git-to-leep-v1`
  row outlives it, and the next import that reaches the commit imports it
  again.
- **Reading a deleted changeset** answers 404. A rebased copy still names
  its deleted original as `via`, and a keyed land retry is answered from
  its record. A client that still has a deleted changeset's body can store
  it again.
- **The numbers.** `--metrics-file` writes the run's numbers as a
  Prometheus textfile (`leep_gc_changesets_deleted`,
  `leep_gc_changesets_condemned_pending`,
  `leep_gc_changeset_collect_batch_seconds_max` and others; ADR 0059
  section 11). Servers export `leep_gc_changesets_rescued_total`,
  `leep_gc_changeset_doom_conflicts_total` and `leep_gc_fence_active`.
- **Alerts:**
  - [LeepUnreachableGcStale](RUNBOOKS.md#leepunreachablegcstale);
  - [LeepChangesetRescueBurst](RUNBOOKS.md#leepchangesetrescueburst);
  - [LeepChangesetDoomStuck](RUNBOOKS.md#leepchangesetdoomstuck);
  - [LeepGcFenceFlagStuck](RUNBOOKS.md#leepgcfenceflagstuck);
  - [LeepChangesetCollectSlow](RUNBOOKS.md#leepchangesetcollectslow).
- **Postgres space.** Deleted rows are reused by later inserts after
  vacuum. The database stops growing by that amount but does not shrink
  without `VACUUM FULL` or `pg_repack`.

What every server already does (phase 1):

- **Store times.** Migration 0007 adds `changesets.stored_at`, written on
  every new changeset; sweeps and the dry run age changesets by it.
- **Rescues.** Before a server stores anything that names an existing
  changeset (a child, a land, a rebase or merge, a ref move including
  `leep undo`, a signature or review), and `leep-git` before an export or
  import writes a mirror map or moves a ref, it checks whether a sweep
  condemned that changeset.
  If so, it rescues it and its condemned ancestors, ancestors first. The
  check reads one row (`gc-fence-active-v1`) at most every 10 s per
  server while no sweep runs.
- **Land batches** read that row on every attempt, and give up with a
  retryable 409 after 60 s
  ([LeepLandBatchDeadline](RUNBOOKS.md#leeplandbatchdeadline)).
- **Land ids outlive originals.** A keyed land retry whose changeset is no
  longer stored is answered from its land id record.

**The gate.** `scripts/unreachable-gc-gate.sh` measures what the sweep
would reclaim against the store's growth, and whether `gc --full` fits
under the backup fence. Run it on a release build, on Postgres, on a host
with at least 4 cores, and never beside production servers.

## Packing blobs

A blob store keeps every object whole in its own file (or bucket object)
until `leep-server repack` packs them (ADR 0029; for `s3://` stores,
ADR 0040). A pack stores each file version
as a zstd delta against the previous version at its path and each tree node
against the same directory one commit earlier, so a long history shrinks by
one to two orders of magnitude (the first 3,795 commits of git/git: 91.2 MB
loose, 4.2 MB packed with its index) and the store holds a handful of files
instead of one per object. Uploads and lone writes stay loose until the next
repack; land batches write their new objects as one pack each, which the
server merges in the background (below, ADR 0068). Since ADR 0100 the server
also runs the delta repack itself once enough loose objects and whole packs
wait ([Automatic delta repack](#automatic-delta-repack)), so the commands
below are for imports you want packed at once, `--full`, and servers with
`--auto-repack off`.

```sh
leep-server repack                    # loose objects into a new pack; merge small packs (ADR 0039)
leep-server repack --full             # every live object into one pack
leep-server repack --level 19         # smaller and slower (zstd level 1..22, default 9)
leep-server repack --json             # the report as JSON
```

It uses the same `--meta` and `--blobs` as the server and runs beside running
servers. By default it is incremental. It walks back from every ref only as
far as the history whose objects are still loose, writes and publishes a new
pack holding the loose objects and the objects of packs written whole (land
batches, imports; compressed against their previous versions, ADR 0100), and
leaves other packs alone, except that it folds in small packs so the count
stays low. It then waits `--fence`
(default 10m: longer than the servers' `--request-timeout` plus clock skew;
the statement term of `gc --fence` does not apply, since repack's fence covers
reads of the loose copies, not metadata writes) and deletes the loose copies and any
packs it merged. `--fence 0` is refused unless `--unsafe-no-fence` is given,
which is only valid with every server stopped. Filesystem blob stores
(`file://` or a path) and object stores (`s3://`) can be packed; a `mem://`
store is refused. Object stores are always packed in full for now (ADR 0040).

The merge rule (`--geometric 2 --max-packs 8`, the defaults): packs whose
sizes in objects already grow by a factor of 2 stay, and the smaller ones are
merged into the new pack, as `git repack --geometric` does. Then the smallest
packs are merged until at most `--max-packs` remain. A merge copies the
merged packs' compressed entries as they are, so it costs about a read of
those packs. The report's `packs_merged`, `frames_reused` and `packs_after`
show what it did.

`--full` walks every changeset, recompresses where a base changed, and
writes one pack of every live object. It is the only mode that drops objects
GC deleted from packs it would otherwise keep, and the only one that writes
the first new version of each file as a delta. An incremental run writes it
whole, because its base is in an older pack. A store kept only by
incremental runs is larger: 51% more pack bytes in the ADR 0039 measurement.
A full repack reuses unchanged entries too, but its walk is linear in the
history: 15 s at 12,000 commits of a synthetic history, against about 0.4 s
for an incremental run over 100 new commits.

The report counts loose objects and packs before, the new pack's size, how
many objects were stored as deltas and how many whole, how many were copied
from merged packs without recompressing, objects dropped because GC had
deleted them, and what is left loose (objects uploaded during the repack). It
also gives the time spent walking, writing, fencing and cleaning up. Only one
repack runs at a time per store (a second one exits with "another repack is
running"). Killing it is safe at any point: the store stays readable, and
the next run (or the next server start) deletes the leftovers. Each run
begins with a sweep (ADR 0080) that deletes temp files, packs without an
index, and packs retired by earlier repacks or background merges whose
fence (this run's `--fence`) has passed; `retired_removed` in the report
counts those.

### Packs written by land batches

Since ADR 0068 a land batch writes its new objects (tree nodes, merged
contents) as one pack instead of a file or bucket object each, and the
server merges these packs in the background so reads search few. Both are
on by default for filesystem and object stores; `mem://` stores keep
neither.

| Flag / env | Default | What it does |
|---|---|---|
| `--land-packs on\|off` / `LEEP_LAND_PACKS` | `on` | Write a batch of new objects as one pack. `off` writes every object loose, as before. |
| `--land-pack-min-objects N` / `LEEP_LAND_PACK_MIN_OBJECTS` | `16` | Fewest new objects written as a pack; fewer stay loose. |
| `--background-repack on\|off` / `LEEP_BACKGROUND_REPACK` | `on` | Merge packs in the background. `off` leaves merging to `leep-server repack`, and reads then search every land pack until it runs. |
| `--background-repack-packs N` / `LEEP_BACKGROUND_REPACK_PACKS` | `32` | Merge when reads search more packs than this. |
| `--background-repack-interval D` / `LEEP_BACKGROUND_REPACK_INTERVAL` | `5s` | How often the pack count is checked and cleanups that are due run. |
| `--background-repack-fence D` / `LEEP_BACKGROUND_REPACK_FENCE` | `--request-timeout` + 1m (`6m`; `10m` with no request timeout) | How long merged packs stay on disk after the merged pack is published, for readers in other processes. Longer than `--request-timeout` plus clock skew, like `repack --fence`; the server warns otherwise. |
| `--background-repack-level N` / `LEEP_BACKGROUND_REPACK_LEVEL` | `3` | zstd level of the merged packs. |

Merges are tiered: a pack's class is `floor(log4(live objects))`, and while
more than `--background-repack-packs` packs are searched the server merges
the packs of the lowest class holding at least four, smallest first, up to
64 packs and 1 GiB, back to back. Packs over 256 MiB are left to
`leep-server repack`. Each object is rewritten at most once per class
(about six), and at most about 32 packs below 256 MiB stay searched; the
packs above it grow by about one per 256 MiB to 1 GiB written, so keep the
occasional `repack --full`. Merges leave loose objects alone and do not
walk history: merged packs hold whole frames, and the automatic delta repack
(below) or `leep-server repack` stores versions as deltas. With the delta
repack on, packs written whole are merged only with each other, so their
frames are still found and compressed. They run one at a time on a thread
at the lowest CPU priority. At most 256 merges, or bytes of merged packs
and packed loose copies up to half the live store (at least 64 MiB, at
most 4 GiB), wait for their fence at once; past that no merge or delta
repack starts until cleanups finish. The fence itself is not shortened. A merge records the packs it merged as retired, in
`packs/retired` (`packs/.retired` in a bucket), right after it publishes
the merged pack (ADR 0080): from then on no server reads or merges them,
and they are deleted a fence later, by the merge's cleanup or, if the
server stopped first, by the sweep every server runs when it starts and at
every background interval (and `leep-server repack` at its start). The
sweep also deletes `.tmp-*` files and packs without an index that a killed
or failed pack write left. Each step takes the store's repack lock (or
lease). A `leep-server repack` started meanwhile waits up to 5 seconds
for the lock, asking again every 50 ms (the lease of an object store:
every 500 ms), which a sweep's moment fits in; held longer (a merge, or
another repack), it exits with "another repack is running on this blob
store ... (waited 5000 ms for it)"; run it again later. Its own clean-up at the start (the sweep)
does not wait: when the lock is taken then, it says it skipped it, and
the holder or a later sweep does that work. On an object store the
error names the lease and until when it is held. A server's own cleanup, sweep or merge that finds
the lock taken does not wait: it skips to the next interval.

What operators see: `packs/retired` lists packs waiting out their fence,
one `<pack id> <unix seconds>` line each; its packs are on disk but not
read. After a restart the pack directory shrinks once the fence of the
packs retired before it passes (`--background-repack-fence`, 6 minutes by
default), and the start-up log line "swept packs left by earlier repacks"
(level info) counts what was deleted. `leep_repack_retired_removed_total`
counts retired packs deleted. Restarting a server inside the fence no
longer makes it merge the same packs again.

### Automatic delta repack

Since ADR 0100 the background repack also compresses new file versions and
tree nodes against their previous versions, as `leep-server repack` does,
so a server with default flags stays near the size a full repack gives
(Leep's own history: 13.4 MB in all instead of 112 MB; see
[PERFORMANCE.md](PERFORMANCE.md), "Automatic delta repack"). Every
`--auto-repack-check-interval` it counts the loose objects and the live
objects of packs written whole (land batches, `leep-git import`); once a
threshold is passed it walks their history and publishes one pack of
deltas, the whole frames included, then deletes what it replaced a fence
later, like a merge (the loose copies it packed are not counted again
meanwhile). A backlog larger than `--auto-repack-batch-bytes` runs in
batches, one a tick, so merges, cleanups and sweeps go on between them and
a restart keeps the batches done. It runs on the background repack's
nice-19 thread and never delays a land. Packs it has compressed are listed
in `packs/considered` (`packs/.considered` in a bucket), so no server
compresses them again; deleting that file only costs one more pass.
Corrupt loose objects it meets stay in place, are logged in its report,
and are not counted again (run `leep-server verify --full --rehash`).

**Segment blobs stay loose** (ADR 0108). The blobs of derived-data
segments and GC mark segments (bytes starting `leep:derived-segment-index-v1`,
`leep:derived-segment-data-v1` or `leep:gc-mark-segment-v1`) are never
packed by the delta runs, an object store's full repack or `leep-server
repack`, and never count as waiting, so they start no run: GC deletes their
bytes outright when it retires them. Expect some loose files at rest (one
per live segment; `left_loose` in `repack --json` output counts those a run
skipped), and a few more between a compaction or mark and the next GC.
Segment blobs packed before the upgrade leave the packs as GC deletes them
and a consolidation drops their bytes.
GC is what bounds them: nothing else deletes a segment blob, so with no
`gc` scheduled they accumulate (one or two per derived seal and GC
checkpoint). Watch `leep_repack_left_loose_objects` and
`leep_repack_left_loose_bytes`; they should fall after each GC run. A check
reads the first bytes of at most 4,096 new loose objects (on an object
store, one ranged GET each), so a large backlog is classified over several
checks; objects not read yet, or whose read failed (logged), count as
waiting meanwhile. `--repack-leave-segments-loose off` packs them again.

**Consolidation** (ADR 0107). A delta run can only compress an object
against a base in the pack it writes, so the first new version at each
path in each run is stored whole (its previous version is in an older
pack). Once nothing waits for a delta run, the task judges its delta
packs: if merging them all into one, and compressing each of those frames
against its previous version, now in the same pack, would save an eighth
of their bytes (`--auto-repack-consolidate-ratio`), or a 64th (at least
64 KiB) once the packs holding that saving are a day old
(`--auto-repack-consolidate-age`; counted from the packs' own write times,
so restarts do not reset it), it does so. Objects
GC deleted from those packs count toward the saving and are dropped. The
history walk stops at the largest delta pack, so it costs the history
written since, and runs again only once enough new whole frames were
written (a 64th of the packs' bytes at the default ratio); the largest
pack's own history is walked once per server start, which finds frames
older merges or servers left whole next to their bases. A consolidation
that fails is logged ("consolidation of delta packs failed") and tried
again after a minute, doubling per failure in a row up to 6 hours. The saving is measured on a sample before each run, so new files
(no previous version) never cause a rewrite. On the land-driven corpus the
packs end at the size `repack --full` gives (PERFORMANCE.md,
"Consolidating delta repack"). A consolidation holds the packs it replaced
for the fence, like a merge; it may pass the cap on bytes waiting for
cleanup when only small merges wait, and otherwise delta runs wait for it
(at most two fences, then one delta run goes and the wait starts again)
so a busy server still gets it. It is checked when
nothing is due for a delta run and right after each delta run.

**The largest packs.** A delta pack larger than
`--auto-repack-consolidate-max-bytes` (2 GiB) is never rewritten in the
background, nor are the largest packs once the delta packs, counted
smallest first, pass 2 GiB in all (half the 4 GiB ceiling on bytes waiting
for cleanup): the server logs "a delta pack is larger than
--auto-repack-consolidate-max-bytes" once per pack and process, leaves it
as it is, and its walks stop at it. Frames whose previous version is in
such a pack stay whole until a `leep-server repack --full`. Raise the limit
if the volume has room for the pack twice over for the fence and a rewrite
of that size at the lowest priority suits you; otherwise schedule
`repack --full` (monthly, say) on such stores.

**History past the walk limit.** Consolidation walks at most 2,000,000
changesets back. On a longer history the server logs "the consolidation's
walk reached its changeset limit" once per largest pack and process, and
whole frames older than that stay whole until a `leep-server repack
--full`.

**After upgrading an existing store** nothing needs to be run: once nothing
waits, the first consolidation check walks the delta packs' history (within
the size limit) and compresses the whole frames that earlier background
merges folded into delta packs, if the saving passes the rules above.
Packs over the size limit are the exception; `repack --full` compresses
those.

| Flag / env | Default | What it does |
|---|---|---|
| `--auto-repack on\|off` / `LEEP_AUTO_REPACK` | `on` | Run the delta repack in the background. Needs `--background-repack on`. |
| `--auto-repack-objects N` / `LEEP_AUTO_REPACK_OBJECTS` | `1024` | Run once this many objects wait (loose, or in whole packs). |
| `--auto-repack-bytes B` / `LEEP_AUTO_REPACK_BYTES` | `32M` | Run once they take this many bytes on disk (`K`, `M`, `G` are powers of 1024). |
| `--auto-repack-max-age D` / `LEEP_AUTO_REPACK_MAX_AGE` | `30m` | Run once any has waited this long, below both thresholds; `off` waits for a threshold. |
| `--auto-repack-check-interval D` / `LEEP_AUTO_REPACK_CHECK_INTERVAL` | `1m` | How often it counts (a listing of the loose shard directories, or one bucket listing). |
| `--auto-repack-batch-bytes B` / `LEEP_AUTO_REPACK_BATCH_BYTES` | `1G` | Bytes one run takes at most (whole packs oldest first, then loose objects; also at most 500,000 objects and 256 packs). The rest runs as further batches, one a background tick, with merges and cleanups between them. |
| `--auto-repack-level N` / `LEEP_AUTO_REPACK_LEVEL` | `9` | zstd level of the packs it writes, 1 to 22. |
| `--auto-repack-object-store-interval D` / `LEEP_AUTO_REPACK_OBJECT_STORE_INTERVAL` | `24h` | Object stores: the shortest time between two automatic full repacks, kept in the bucket (`packs/.last-full`), so restarts and replicas share it. |
| `--auto-repack-consolidate on\|off` / `LEEP_AUTO_REPACK_CONSOLIDATE` | `on` | Consolidate the delta packs (ADR 0107; filesystem stores). Off leaves the first new version at each path per run whole until a `repack --full`. |
| `--auto-repack-consolidate-ratio N` / `LEEP_AUTO_REPACK_CONSOLIDATE_RATIO` | `8` | Consolidate once it would save `1/N` of the bytes of the packs it rewrites. |
| `--auto-repack-consolidate-age D` / `LEEP_AUTO_REPACK_CONSOLIDATE_AGE` | `24h` | Also consolidate once it would save a 64th of those bytes (at least 64 KiB) and the packs holding that saving are this old (the largest pack's file time and the other packs' oldest records), or this process has seen it this long; `off` leaves only the ratio. |
| `--auto-repack-consolidate-max-bytes B` / `LEEP_AUTO_REPACK_CONSOLIDATE_MAX_BYTES` | `2G` | Never rewrite a delta pack larger than this in the background; logged once, left to `repack --full`. |
| `--repack-leave-segments-loose on\|off` / `LEEP_REPACK_LEAVE_SEGMENTS_LOOSE` | `on` | Leave derived-data and GC mark segment blobs loose (ADR 0108), in the background repack and in `leep-server repack` (which takes the same flag). `off` packs them like any loose object, as before. |

What operators no longer need: the nightly or hourly incremental `repack`
cron, the loose-object count job, and (since ADR 0107) the weekly
`repack --full`, on filesystem servers with the defaults and delta packs
under `--auto-repack-consolidate-max-bytes`: consolidation drops objects GC
deleted from the delta packs and compresses the first new versions the runs
stored whole. Keep `gc`, and a `repack --full` now and then on stores with
packs over the limit.

**Delta chains** are capped at 63 (32 before ADR 0101), so a file edited
hundreds of times stores a whole version every 64 instead of every 33. A
read of the deepest version decodes 64 frames; on a filesystem store that
is still one planned read of the chain, on an object store one ranged
request (PERFORMANCE.md, "Delta chain cap"). Every release since ADR 0029
reads such packs, so upgrading and going back need nothing; readers of this
release accept chains of up to 255, for a later, higher cap.

**Object stores** have no incremental repack yet: the server runs a full
repack (it walks all history and rewrites every pack, through the bucket)
once the bytes waiting reach a quarter of the store and at least 64 MiB,
never for age alone, and at most once per
`--auto-repack-object-store-interval` across restarts and servers. On a large bucket, raise the
interval or keep `repack` on your own schedule with `--auto-repack off`.

**After a large import** the backlog runs in batches of
`--auto-repack-batch-bytes`; each batch's walk still passes through the
unpacked history, so on a history the size of Linux the whole backlog is
hours of one low-priority core (a full repack of Linux took 4 h 55 min on
one VPS). Lands go on meanwhile, and so do merges and cleanups. To control when it happens,
run `leep-server repack` yourself first, or start servers with
`--auto-repack off` until then.

**Several servers on one store** each run the task; the repack lock (or
lease) lets one run at a time and the others skip ("busy" in
`leep_repack_auto_skipped_total`). To keep the work on one host, pass
`--auto-repack off` on the others.

**To turn it off**: `--auto-repack off` (or `LEEP_AUTO_REPACK=off`), and
schedule `repack` as below. `--background-repack off` turns off merges and
the delta repack.

Metrics: `leep_repack_auto_runs_total{outcome}`,
`leep_repack_auto_skipped_total{reason}`, `leep_repack_auto_seconds`,
`leep_repack_auto_waiting_objects` and `_bytes`,
`leep_repack_consolidate_runs_total{outcome}`,
`leep_repack_whole_bytes_outside_largest`, and
`leep_blob_store_size_ratio` ([Metrics](#metrics)). The log lines
"automatic delta repack published a pack" and "consolidated delta packs"
(level info) give each run's objects, deltas, whole frames and time.

**Leftovers from before ADR 0080.** Older servers stopped inside a fence
left merged packs published beside the pack that replaced them, and each
restart merged them again, so a long-running store can hold many copies
of the same objects (one store grew from 1.5 GB to 9.3 GB of packs). Those
packs were never recorded as retired, so the sweep does not delete them.
Reclaim the space once after upgrading every server: run
`leep-server repack --full` (beside running servers; it needs free space
for the new pack, about the store's live packed size). It merges every pack
into one, which holds each object once, retires the rest and deletes them
after its `--fence`. A plain `leep-server repack` cleans temp files and
packs without an index, but merges only by the geometric rule.

**Upgrade window.** Servers before ADR 0080 ignore `packs/retired`: they
keep searching retired packs (harmless; every object in them is also in a
searched pack) and their background merges may merge them again, writing
the copies this change avoids, while new servers delete them after the
fence. Upgrade every server sharing a store, then reclaim as above.

On an object store, upgrade every server before land packs are written
there: a server built before ADR 0068 lists `packs/` on a miss at most
every 5 s and may briefly miss the objects of a land pack another server
just wrote.

When to run it, with `--auto-repack off` (with it on, only `--full` needs a
schedule, and only for delta packs over `--auto-repack-consolidate-max-bytes`): after a large import, then incremental runs often and a full
one rarely. The incremental run's cost follows the new history, so daily or
hourly both suit. Run `--full` weekly to monthly, depending on how much
GC deletes and how much the pack bytes grow between full runs. Run both after
`gc`, so deleted objects are dropped:

```cron
# `sudo crontab -u leep -e`
PATH=/usr/local/bin:/usr/bin:/bin
# 03:17 daily: collect garbage; 04:37 daily: incremental repack; Sunday 05:07: full repack
17 3 * * *  flock -n /var/lib/leep/gc.lock  leep-cron gc leep-env leep-server gc
37 4 * * *  leep-env leep-server repack
7 5 * * 0   leep-env leep-server repack --full
```
The daily and weekly jobs may collide; the second one exits with "another
repack is running" and the next day's run picks up.

**Filesystem stores: schedule it, or run out of inodes.** A filesystem blob
store spends one inode per loose object, whatever its size, and an
unpacked store can exhaust the filesystem's inodes with most of its space
free: writes then fail with `No space left on device`. One VPS reached
3,474 free inodes of 9.96M with 42 GB free, from about 9.9M loose blobs
that load tests (about 27,000 files a run) left in a store nobody
repacked. So on every filesystem store:

- Keep `--auto-repack on` (the default), which packs loose objects once
  1,024 wait. With it off, run the incremental `repack` on a schedule,
  nightly as above (hourly
  for a busy fleet), and also after load tests and large imports, or
  whenever the loose objects pass a count you choose, such as 100,000.
  `leep_repack_auto_waiting_objects` counts them while the automatic
  repack is on; otherwise count them in the job, stopping early so a large
  store costs little:
  ```sh
  loose=$(find /var/lib/leep/blobs/[0-9a-f][0-9a-f] -type f ! -name '.*' | head -n 100001 | wc -l)
  [ "$loose" -gt 100000 ] && leep-cron repack leep-server repack
  ```
  (`leep-cron` is the wrapper in [Cron wrappers](RUNBOOKS.md#cron-wrappers).)
  The `loose_before` and `loose_after` of `repack --json` report the same
  count for each run.
- Alert on inodes: the optional `leep-host-inodes` group in
  [Suggested alerts](#suggested-alerts) (node_exporter).
- Size the volume for inodes, not only bytes. ext4 fixes its inode count
  when the filesystem is made (by default one per 16 KiB of space) and it
  cannot be raised later. Make a dedicated blob volume with a smaller inode
  ratio (`mkfs.ext4 -i 4096`), use a filesystem that allocates inodes as
  needed (XFS), keep the store packed, or put blobs in `s3://`, where
  objects cost no inodes.

A first repack of millions of loose objects takes hours, and the inodes come
back only when it finishes (after the fence and cleanup):
[LeepInodesLow](RUNBOOKS.md#leepinodeslow) has the measured times.

GC and repack may overlap. Live blobs are safe, and a blob GC deletes stays
deleted, with one exception: if a repack is just then deleting the loose copies
it packed, it can put the blob back, stored and readable, until the next `gc`
deletes it. Versions before 2026-12-17 could also leave a blob behind that GC
deleted as a repack published its pack. When a blob has to be gone for good, run
`gc` once more with no repack running.
GC deletes a packed blob by appending a line to `packs/tombstones`. A repack
leaves those blobs out of every pack it writes, and drops the lines of the
packs it replaces. Reads of packed blobs decode a delta chain (at most 32
entries), which the store's cache of decoded objects and the server's blob
cache absorb; [PERFORMANCE.md](PERFORMANCE.md) has the measured latencies.
Backups copy packs as files into the backup pool (ADR 0039; see "Backup and
restore"), so restoring a packed store gives a packed store.

Do not delete anything under `packs/` by hand, and do not delete
`.repack-*` files in the shard directories: each is a whole object that a
restarted server's first sweep (or the next repack) puts back. `.tmp-*` files under `packs/` belong to a running
repack or pack write, or are leftovers the next sweep deletes.
`packs/retired` is the record that keeps retired packs unread; deleting it
makes them searched and merged again until a repack retires them anew.

**Restoring from a raw copy.** If you restore a filesystem blob store from
a directory copy of a live store (`rsync`, `cp`, a non-atomic snapshot)
rather than with `leep-server backup` and `restore`, delete
`packs/retired` from the copy before starting servers on it. The copy can
hold a retired pack and the record that hides it but not the pack that
replaced it (copied before it was published, or the record copied after
it), and the record would then hide, and a sweep would delete, the only
copy of those objects. Without the record those packs are searched again
and the next merge folds them in. The same applies to `packs/.retired` in
a bucket copied object by object.

### Packing an object store (`s3://`)

The same command and flags. Differences from a filesystem store:

- **Local disk.** The repack downloads the packs it replaces and writes the
  new pack to a temp file before uploading it, so the machine running it
  needs free space in `TMPDIR` of about twice the packed size (plus the new
  pack). A full repack reads every loose object once (one GET each, 32 at a
  time) and every pack once.
- **Conditional writes.** One repack at a time is enforced with a lease
  object, `packs/repack.lease`, created with `If-None-Match` and renewed
  with `If-Match`. AWS S3, MinIO, Cloudflare R2 and GCS support these; a
  bucket that does not makes `repack` exit with a storage error before it
  writes anything. Reads do not need them.
- **A killed repack holds the lease for up to 10 minutes.** A second repack
  in that time waits 5 seconds, then exits with "another repack is running
  ... until unix time T (waited 5000 ms for it)". Wait until T, or, if you
  are sure no repack is running, delete `packs/repack.lease`. Everything else a kill leaves is cleaned by the next
  runs or sweeps: a `.pack` with no `.idx` is deleted once it is older than
  the lease TTL, and retired packs (`packs/.retired`) once their fence has
  passed. The background repack reads `packs/.retired` (one GET) at each
  interval and takes the lease for a sweep only when a retired pack is due;
  a server start and `leep-server repack` always sweep under the lease.
- **Incomplete multipart uploads** from a killed repack are invisible but
  billed. Give the bucket a lifecycle rule that aborts incomplete multipart
  uploads after a day (`AbortIncompleteMultipartUpload`, `DaysAfterInitiation:
  1`).
- **Tombstones** are empty objects under `packs/tombstones/<pack id>/`, one
  per blob GC deleted from a pack; the next full repack removes them with
  their pack. Do not delete them by hand.
- **Readers** fetch each pack's index once and keep it in memory. A server
  notices a pack another process published on its next miss, listing
  `packs/` at most every 5 s; the repack's fence (minutes) keeps every object
  readable until then. A packed read costs one GET for the loose miss plus
  one ranged GET in the common case; `contains` of a packed blob costs three
  HEADs. ADR 0040 has the full request costs.

Backups (`leep-server backup`) read a packed object store like an unpacked
one.

## Verify and repair

`leep-server verify` checks a store against itself and `leep-server repair`
fixes the part of it that can be fixed (ADR 0025). Both work offline on the
stores, with the same `--meta` and `--blobs` as the server and no server
needed, and both are safe beside running servers: `verify` writes nothing, and
`repair` writes only derived rows, which are pure functions of content. They
never create a database or a blob directory that does not exist.

Run `verify`:

- after restoring a backup, before pointing servers at it (`restore` already
  runs the cheap closure check; `--full --rehash` is the thorough one);
- after upgrading, and after a crash, a disk or volume problem, or a bad
  migration;
- when an answer looks wrong (a log, a blame, a search, an `is_ancestor` that
  disagrees with another), because a damaged derived row changes answers
  silently;
- on a schedule: the default mode is cheap enough for a daily cron job, and
  `--full --rehash` for a weekly one from a replica or in a quiet window.

```sh
leep-server verify                             # sample: complete reachability and ref log, sampled derived rows
leep-server verify --full                      # recompute every derived row; also changesets no ref reaches
leep-server verify --full --rehash             # also re-hash the bytes of every reachable blob
leep-server verify --ref main --derived generation skiplist   # one ref, some kinds
leep-server verify --json > report.json        # the same report as one JSON object
```

Exit status is `0` for a clean store, `1` when it found problems and `2` when
it could not run (an unknown ref or kind, a database that does not exist, a
store that could not be reached). Progress goes to stderr every few seconds
and the report to stdout. `--rehash` is the flag that re-reads blob bytes;
`--blobs` is the blob store URL.

Under `derived rows`, `not indexed` counts changesets with no row of that
kind yet (`missing` in the JSON). Most kinds (`history-tree-v4`,
`log-filter-v1`, `git-commit-v1` and the like) are derived when a query first
needs them, so a clean `--full` run on a store that was never warmed shows
many, and that is not damage. An absent row that would change an answer (a
review index or squash hold row) also counts as `mismatched` and is reported
as a problem of its own.

What each mode costs, for a store of N changesets and F distinct files:

| Mode | Reads | Notes |
|---|---|---|
| default | every changeset twice, every new tree node once, one existence check per distinct blob, the ref log, and about 256 rows of each kind | memory about 100 bytes per changeset plus 50 per tree node and blob |
| `--full` | the above, plus a recomputation of every derived row: tree nodes along every changeset's changes, history nodes, every trigram row against its blob | the cost of deriving everything again; read-only. Time: about 40 ms per changeset with every blame row recomputed (509 s for 13,148 changesets of a soak store, 8 vCPUs), about 25 ms with the default blame budget (332 s for the same store). Memory: about 2-3 MiB more per 10,000 changesets (the sets of what was compared), not bounded; and up to 64 MiB of history parts, whatever `--derive-cache-bytes` says |
| `--rehash` | additionally every reachable blob's bytes, eight at a time | I/O bound: the size of the repository |

See [PERFORMANCE.md](PERFORMANCE.md#verify) for measured times.

**Blame rows.** Every blame row of a ref's tip is checked against its file,
line by line, and each changeset it credits is read. Recomputing a row walks
the file's history: about 3 s a row on a store of 13,000 changesets, more as
the history deepens. A recomputation that differs only adds a note (blame
diffs run under a time limit), so by default `verify` recomputes as many rows
as 30 s allows, at least one, starting at an offset it takes from the clock
and prints: `blame rows recomputed: N of M (offset X, G gone meanwhile)`, and
`blame_offset` in the JSON. Runs on different days cover different rows;
`--blame-offset X` repeats a run's choice, and `--blame-recompute all`
recomputes every row, at the cost above. A row a repair or gc dropped before
its turn is counted as gone (`blame_rows_vanished`), not as recomputed.
A blame with more merges and renames to follow than one request walks below
(1,024) is recomputed in rounds, each going on above what the last one left,
as a server finishes such a blame over several requests, so a sound row is
compared with a finished blame. A row whose rounds the budget stops first,
or that stops going further, is not checked: it counts as `unverifiable`
and a note says `was not checked`, never that it differs. The rounds keep
the blames of the walks they finished in memory until the row is done.

`--full` reads every blame row and checks those keyed by a ref tip and the
path they name. The others are counted, not checked (`blame rows of no ref
tip`, `blame_rows_of_no_tip`): rows of earlier tips, which blames of old
changesets still use, and tip rows whose path field is damaged. A tip's file
with no blame row is not counted as `missing` under `--full`, unlike the
default mode's sample: a blame computes a missing row and stores it, so a
missing row costs one slow blame, never a wrong one.

### Reading the report

The report lists what it looked at (refs, changesets, tree nodes, blobs, ref
log entries), then per derived kind how many rows it compared (`checked`),
how many changesets had no row (`missing`, not a problem: rows derive on
demand and a crash leaves some missing), how many were wrong (`mismatched`),
how many it could not recompute because an input is damaged (`unverifiable`)
and how many it had to skip because the row's subject is gone (`skipped`: a
trigram row whose blob GC collected). Then each problem, with the kind, row
key, changeset, path or ref that locates it, and `result: clean` or the number
found. `notes` explain what sampling did, and mention blame rows that differ
from a recomputation but agree with the file (blame diffs run under a time
limit, so two answers can both be right).

`stale_patches` (`tree-trigrams-v2`) counts directory filter rows that are
patches on a keyframe no longer stored, what keyframe expiry (ADR 0109)
leaves behind. `verify` reports one as `mismatched`, and `repair rederive`
rewrites it whole, only when its tree is in the search window; others are
left alone (a search of their tree reads no filter: slower, not wrong). The
window is retention's default, 14 days, not the servers'
`--search-retention`: with a longer retention, such rows of trees between 14
days and it are left alone; with a shorter one, `repair` may rewrite rows
retention deletes later anyway.

In sample mode a derived mismatch at a changeset may come from a damaged row
at one of its parents that was not sampled; `--full` finds the row that is
actually damaged and reports only it, because it compares each row with what
its parents' true rows imply.

### Runbook: verify found X

Fix problems in this order, because later checks assume the earlier ones:
history, trees and blobs first, derived rows after.

| Finding | What it means | What to do |
|---|---|---|
| `missing_changeset`, `corrupt_changeset` | A changeset row is gone or does not hash to its id; the report names the child that needs it | Not repairable: changesets are source data. Restore the `changesets` row from a backup (`verify` then checks everything again). Do not delete the referencing ref; `leep undo` and the ref log can show where it pointed before |
| `stored_parent_missing` | A stored changeset names a parent that is not stored, whether or not a ref reaches it (every changeset under `--full`, the sample otherwise). The changeset sweep (ADR 0059) deletes children before parents, so this is never its normal state | Not repairable by `repair`. Restore the parent's `changesets` row from a backup taken before the sweep. Report it: a sweep or a restore went wrong |
| `missing_tree`, `corrupt_tree` | A tree node is absent, its bytes do not hash to its address, or the store cannot read it (a packed entry that does not decode). The report gives the oldest changeset that reaches it and the directory | `leep-server repair rederive --kind root_tree` rewrites every node from the changes that introduced it, for the changesets in scope, and `verify` confirms. If it reports `rederive_failed`, an input blob is missing; restore it first |
| `missing_blob` | A file blob a changeset names is gone (a bad restore, a deleted file, a GC bug). The report names the changeset and path | Not recomputable. Restore the blob from the blob store's backup; its address is in the report, `blobs/<hex[0..2]>/<hex[2..]>`. Once you have the bytes (a client's `~/.cache/leep/objects` may still hold them) `PUT /v1/blobs/{hash}` stores them again |
| `corrupt_blob`, `blob_size_mismatch` (`--rehash`) | The bytes under a blob's address do not hash to it, are not the declared length, or the store cannot read them (a packed entry that does not decode; a `--full` trigram check finds these too) | Delete the file and restore from backup, as for a missing blob. Until then reads of it return the damaged bytes |
| `derived_mismatch` | A derived row differs from its recomputation. The report gives kind, row key and changeset | `leep-server repair rederive --kind <kind>` and run `verify --full` again. Find out why (disk, restore, an old version): derived rows are only ever wrong through damage |
| (note) `log-filter-v1 merge row(s) hold exactly what the merge brings in` | Not a problem. Past the side-walk budget (200,000 changesets) this version stores a superset in a merge's `log-filter-v1` row, and rows written before the budget (ADR 0047's code) hold the exact set. Both are valid (ADR 0051). `verify` walks such a merge again without the budget and accepts the row when it is that exact set. A row a build with a different budget wrote is not recognised and is reported as `derived_mismatch` | Nothing. `repair rederive --kind log-filter-v1` would rewrite those rows as this version writes them, which changes no answer |
| `derived_unverifiable` | A row could not be recomputed because something it reads is damaged | Fix the damaged tree node, blob or parent, then verify again |
| `corrupt_history_node`, `missing_history_node` | A part of a history pack fails its checksum or does not decode, a `history-node-v4` row holds another part than its key says, a split node's chunk does not fit its list, a patch does not fit its keyframe, or a `history-tree-v4` row, chunk list or patch points at nothing | `repair rederive --kind history-tree-v4` rewrites the packs. Or `repair drop --kind history-tree-v4` and let the index rebuild on the next path query (slow on a long history: it derives the whole index at once) |
| `bad_attestation`, `invalid_signature` | A signature or review row does not decode, does not belong to any changeset, or a signature does not verify | These are not derived from history and are never rewritten by `repair`. Restore the row from a backup, or delete it with SQL if it is junk, and have the author sign again |
| `missing_review_index`, `stale_review_index` | The review index (ADR 0128). Missing: while the index is in use, a review has no `review-by-changeset-v1` row, so a land would not see it (`--full` only: a review row alone does not say its changeset). Stale: an index row names a review that is not stored; decisions read the review and find none, so it only costs a read (the rows checked, in either mode). An index row that does not decode or sits under another key is `bad_attestation` | Missing: `leep-server index-reviews` writes it. Stale or `bad_attestation`: `leep-server repair drop --kind review-by-changeset-v1`, then `leep-server index-reviews`. `repair rederive` does not write these rows |
| `missing_squash_held` | `--full`, once `index-squash-holds` has set its marker: a `squash-of-v1` row names a changeset whose `squash-held-v1` row does not name the squash, so a merge could miss a base the squash gives (ADR 0129). Before the marker such entries are only counted as missing. An entry naming a squash that is not stored, or whose row does not name the key, is stale: counted as skipped, not a problem (a write that failed after its appends, or a swept squash). A `squash-held-v1` row that does not decode or is out of order is `bad_attestation` | `leep-server index-squash-holds`, which rewrites both. Find out how the entry was lost: a server older than the marker storing squashes is the expected cause |
| `bad_rebased_origin`, `bad_gc_row` | Bookkeeping rows that are malformed or name changesets that do not exist (a rebased-origin row may name a swept original, but must agree with its copy's `leep.rebased_from`) | A rebased-origin row that is not a changeset id: `leep-server repair rebased-origin` rewrites it from its copy's `leep.rebased_from`. Otherwise restore from a backup. A bad GC row can be deleted with SQL while no `gc` runs; `repair` refuses to touch them |
| `bad_gc_segment` | A GC mark segment the manifest names does not decode, or holds a different number of marks (ADR 0103). One that is not stored is only a note (normal after restoring a backup taken while `gc` ran) | Nothing is lost: the next `gc` trusts only the segments before it, walks the rest and stops naming it. Run `gc` (or `gc --full`) |
| `bad_derived_manifest` | The `derived-segments-v1` row does not decode (ADR 0104). No derived segment is read (rows still are), and `gc` keeps every blob that starts like a derived segment (it cannot tell live segments from orphans) while collecting the rest | In mode `build` every row is still stored: the next derived segments pass replaces the row. After `retire`, a pass refuses to; run `repair drop --kind skiplist --kind history-tree-v4` (it replaces the manifest with an empty one and drops the rows), then `repair rederive --kind history-tree-v4 --missing` or let reads derive them |
| `bad_derived_segment` | A live derived segment's index or data does not decode (ADR 0104). One that is not stored is only a note (a lost blob, an older `gc` that collected it, or a backup taken by an older `leep-server`, whose listing copy could reach a segment after `gc` had collected it, a merge having retired it since the metadata snapshot) | Nothing wrong is read: its keys read as rows or derive again, and the next pass drops it from the manifest and seals the rows again. After `retire`, `repair rederive --kind skiplist --kind history-tree-v4 --missing` writes the rows at once |
| `reflog_divergence` | A ref's newest ref log entry does not say where the ref is now | Someone changed the `refs` table or the log directly, or a restore mixed two points in time. Decide which is right: if the ref is right, the log is merely incomplete and nothing breaks; if the log is right, `leep undo`-style recovery is `POST /v1/refs/{name}` to the logged value. `repair` never edits either |
| `reflog_chain_break` | An entry's `new` does not equal the next entry's `old`: an entry was removed or edited | The log is the record of what happened; restore it from a backup if you need it complete. Refs are unaffected |

After a repair, run `verify --full` again. A store that is clean under
`--full --rehash` has every reachable object intact and every derived row
equal to what the history implies.

### Repair

```sh
leep-server repair rederive --kind generation --dry-run   # what would change; exit 1 if anything would
leep-server repair rederive --kind skiplist               # also checks generation, which it reads
leep-server repair rederive --kind root_tree --ref main   # only the history of one ref
leep-server repair rederive --kind all                    # every kind that can be recomputed
leep-server repair rederive --kind history-tree-v4 --missing --jobs 16   # build an index after an import; resumable
leep-server repair drop --kind blame-v3 blob-trigrams-v2  # delete rows; they derive again when asked for
leep-server repair drop --kind history-tree-v4 --dry-run  # also removes history-node-v4; counts only
leep-server repair rebased-origin --dry-run               # rebased-origin rows that do not decode; exit 1 if any
```

A `root_tree` rederive (also `--kind all`) without `--missing` stores the
whole tree of every changeset in its range, including the trees that
`--lazy-create-trees on` left out (ADR 0069): rebuilding each tree is how
it restores lost nodes. Check the free disk first; a whole store's trees
can take as much as the store's tree nodes would if every create had
stored its own. `--missing` recomputes only changesets without a row, so it
does not restore a lost tree whose `root_tree` row is still there.

`rebased-origin` rewrites each `rebased-origin-v1` row that does not decode
(a land whose chain it is on refuses until then) from its copy's
`leep.rebased_from`, which the server's rebase set to the same original.
It swaps against the damaged bytes, so it is safe beside servers and to
repeat. A row that decodes is never rewritten, even one `verify` reports
as disagreeing with its copy: its value may be what keeps an original from
the changeset sweep. It exits `1` when a row could not be rewritten (the
copy is gone, or names no single original) or, with `--dry-run`, when one
would be.

`rederive` walks the chosen changesets parents first, recomputes each
selected kind and every kind it depends on (so a skiplist is never rebuilt
from a damaged generation, nor a merge's history from a damaged last merge),
and writes rows that are missing or wrong.
Changesets whose parents are done are recomputed side by side, `--jobs` at a
time (default the cores, up to 8; ADR 0050); `--missing` only fills absent
rows (see [Indexing a large history](#indexing-a-large-history)). It reports per
kind how many it examined, how many were already right, how many it wrote, and
how many it could not recompute. Rows no query ever asked for are written too:
for the lazily derived kinds that is eager derivation, which is also how to
warm an index after a restore. It is safe to repeat and to run beside servers;
the servers write the same bytes (for `history-tree-v4`, the same packs:
their compressed bytes may differ between zstd versions, and `verify` and
`repair` compare them uncompressed). `root_tree` and `history-tree-v4` also
rewrite the tree nodes and history pack parts they derive, which is what
restores a missing or damaged one. The search kinds
(`blob-trigrams-keyframe-v2`, `blob-trigrams-v2`,
`tree-trigrams-keyframe-v2`, `tree-trigrams-v2`) are rewritten for the rows
that exist; use `derive-search REV` to build rows that do not. A directory
filter is compared by the filter it stands for, and a blob row by the set it
stands for, not their bytes (a patch is applied to its keyframe first, ADR
0094, ADR 0102), and one that differs is rewritten whole. Keyframes must
match byte for byte and are checked first.

A running server keeps decoded skiplists and search directory filters in
memory once read. A correct row never changes, so the copies never go
stale, but one that was damaged when a server read it stays cached there:
after `rederive --kind skiplist` (or `all`) has written rows it found
wrong, restart the servers that were running.

`rederive` exits `1` for a real run when a row could not be recomputed or a
changeset in scope could not be read (reported as `rederive_failed`, counted
in `unreadable_changesets` in the JSON report), and `0` only when neither
happened. A blob that cannot be read leaves its trigram row `skipped`;
`verify` reports the blob.

`drop` removes every row of a kind and the kind then derives again on demand.
A kind that is a large share of `derived` is deleted by walking the table in
storage order, a range of pages per transaction of under a second; a small one
in key-order batches of 10,000 (ADR 0052). The kinds of one command go in one
walk, with a progress line (rows, rate, position, ETA) every ten seconds, and
`--dry-run` counts rows from the index without reading values. A kind that
vouches for the rows of another (a marker saying they are complete) goes
first, in a walk of its own, so a drop stopped part way never leaves a marker
over rows that are gone; the first progress line names the kinds in the order they go. It is safe
beside servers: rows of other kinds are untouched, and a row of the dropped
kind that a server writes while it runs may survive, as one written just after
it would. A stopped `drop` is finished by running it again. It changes no answer, only latency: the next query that needs a row
derives it, and for `generation`, `skiplist`, `root_tree` and `history-tree-v4` on a
long history the first query derives the whole history. Warm them with
`repair rederive` instead of waiting for a user. Dropping `history-tree-v4` also
drops `history-node-v4`, because only it refers to those rows. `drop` also
accepts the retired `history-tree-v1`, `history-tree-v2` and `history-tree-v3`
(with `history-node-v1`, `history-node-v2` and `history-node-v3`), the
retired blame caches `blame` and `blame-v2`, the retired directory filters
`tree-trigrams-v1`, which current servers no longer use, and the retired
blob rows `blob-trigrams-v1`, which current servers read only for a blob
without a `blob-trigrams-v2` row; see [Upgrading](#upgrading). Dropping
`tree-trigrams-v2` also drops `tree-trigrams-keyframe-v2`, and dropping
`blob-trigrams-v2` also drops `blob-trigrams-keyframe-v2`, whose rows only
their patches read.

Kinds that cannot be rederived (and so are refused by `drop` with an
explanation and exit status 2): `signature-v1`, `review-v1` and `review-source-v1` (clients wrote
them), `review-by-changeset-complete-v1` (`index-reviews --undo` removes it), `rebased-origin-v1` (written by rebase; `land`'s retry detection depends
on it), `blob-claim-v1`, `blob-condemned-v1`, `blob-rescue-v1`, `blob-doom-v1`, `blob-doom-seen-v1`, `gc-mark-v1`,
`gc-mark-segments-v1` (the GC fence and marks, ADR 0012, 0033, 0103), `derived-segments-v1` (ADR 0104; drop `skiplist` or `history-tree-v4` instead), `history-node-v4` (or `-v3`, `-v2`, `-v1`) and
`tree-trigrams-keyframe-v2` on their own, and the ref log. The full table
with reasons is in ADR 0025. `blame-v3` can be dropped but not rederived: its rows
are keyed by a hash of (changeset, path) and cannot be listed.
`review-by-changeset-v1` can be dropped too: its marker
`review-by-changeset-complete-v1` goes first, lands then look every reviewer
up, and `leep-server index-reviews` writes both again (ADR 0128).

**Restart servers after a repair of the search kinds.** A running server
keeps the `tree-trigrams-v2` and `tree-trigrams-keyframe-v2` rows its
searches read in memory (see
[Connection pool and caches](#connection-pool-and-caches)). `repair rederive`
overwrites a damaged row in place and `repair drop --kind tree-trigrams-v2`
deletes them, but both run in their own process, so a server that cached a
damaged row before the repair keeps using it until it restarts. A correct row
is never stale (a `tree-trigrams-v2` row rewritten by another derivation
stands for the same filter); only a damaged one outlives the repair this way.
After repairing or dropping `tree-trigrams-v2`, restart each `leep-server` (a
rolling restart is enough).

Everything `repair` changes is derived data. If a repair makes things worse
(it cannot, short of a bug), `repair drop` of the same kind returns the store
to "derives on demand".

## Backup and restore

`leep-server backup` takes a consistent copy of both stores while servers and
GC keep running, and `leep-server restore` puts it back (ADR 0026). A backup
is only worth having if it has been restored: the drill below is part of the
procedure, not an extra.

### What to back up

| What | Where it lives | How |
|---|---|---|
| Metadata: changesets and their compression dictionaries, refs, ref log, signatures, reviews, review requests, notes, derived data (not leases, sessions or events, which describe live servers and agents) | SQLite file or Postgres database (`--meta`) | `leep-server backup` |
| Blobs: file contents and tree nodes | filesystem directory or S3 bucket (`--blobs`) | `leep-server backup` |
| Configuration: tokens file, signing keys file, review policy file, TLS/proxy config | wherever you keep it | your configuration management; **not in the stores and not in the backup** |

Back up the configuration files with the deployment's other configuration. A
restored store with lost tokens still works, but nobody can authenticate to it
until tokens are issued again (`leep-server gen-token`).

### Taking a backup

Run every command here with the server's settings and as the server's user, for
example `sudo -u leep leep-env leep-server backup ...` ([the `leep-env`
wrapper](DEPLOY.md#subcommands-and-a-first-client)). The parent of `--out` must
exist and that user must be able to write there: `sudo install -d -m 0700 -o
leep -g leep /backups/leep`. The directory of `--metrics-file` must exist and
be writable too; a backup checks that first and does not start without it.

```sh
leep-server backup --out /backups/leep                 # uses LEEP_META and LEEP_BLOBS as the source
leep-server backup --out /backups/leep --rehash        # also re-hash every referenced blob (slow, thorough)
leep-server backup --out /backups/leep --blobs-to s3://my-backups?region=us-east-1   # blobs go to a bucket
leep-server backup --out /backups/leep --metrics-file /var/lib/node_exporter/textfile/leep_backup.prom
```

`--out` becomes a directory with one blob pool shared by every snapshot and one
directory per run:

```
/backups/leep/blobs/ab/cdef...                       the pool, only ever added to
/backups/leep/snapshots/20261016T031500Z/meta.db     metadata as of one instant
/backups/leep/snapshots/20261016T031500Z/manifest.json   written last: the snapshot exists once this does
```

What a run does, in order, and why the order matters:

1. **Metadata first**, in one read transaction (`REPEATABLE READ` on Postgres),
   written to `meta.db`. Its instant is the backup's recovery point.
2. **Blobs second**: first the live derived and GC mark segments the snapshot's
   manifests name (below), then every blob the pool lacks. Blobs are immutable and
   named by their content, so "already there" is proof it is right and the
   second backup copies only what is new (a store with nothing new costs two
   directory or bucket listings).
3. **Check**: every changeset in the snapshot is walked against the pool, and
   every tree node and blob it names must be there. This is what proves the two
   halves match; the result is stored in the manifest.

Metadata before blobs is the whole consistency argument. A blob that a stored
changeset needs is never deleted (ADR 0012), so everything the snapshot needs
is in the blob store when step 2 looks, no matter what lands or what GC deletes
meanwhile; copying blobs first would miss blobs of changesets landed between
the two. Segment blobs (ADR 0103, 0104) are the exception: a metadata row names
them, not a changeset, and a compactor merge can retire a segment the snapshot
names, after which `gc` may collect it while a long listing copy is still on
its way to it. So the backup copies those first, right after the snapshot, and
the check counts a live derived segment missing from the copy as a problem once
its family's store feature is recorded (it may hold the only copy of retired
rows); otherwise, and for GC mark segments, it is a note. So there is **no need
to stop servers or pause GC**, and no `gc collect` schedule has to avoid the
backup window. If a backup's check ever
finds a missing blob (a GC bug, `gc --unsafe-no-fence` run under live servers, a
store that was already damaged) the backup is sealed as failed, prints the
problems, exits 1 and `restore` refuses it.

Exit status: `0` sealed and the check clean, `1` sealed but the check found
problems (do not rely on that snapshot), `2` could not run (nothing sealed),
`3` sealed and the check clean, but the metrics file could not be written (the
snapshot is good; fix the metrics path, or the alerts will call it stale).
`--json` prints the manifest and problems as one object. Progress goes to
stderr. The `applying schema migration` lines a run logs are the snapshot's
own new `meta.db` being created at the current schema; the source store is
never migrated.

Things to know:

- **Source of truth.** `backup` only reads the source. It refuses a source that
  does not exist (it never creates one), one with pending migrations (run
  `leep-server migrate`, ADR 0023) and one newer than the binary.
- **Where to put it.** On a different disk, host and failure domain from the
  stores. The pool holds all repository content and the snapshots hold review
  and signature history: put it on encrypted storage.
- **Memory.** Each blob is read whole while it is copied, so memory is about
  `--concurrency` (default 8) times your largest blob. Lower it for very large
  blobs.
- **Long snapshots.** The metadata read transaction lasts as long as the
  metadata takes to stream. On Postgres it holds back vacuum for that time; on
  SQLite it delays WAL checkpoints. Metadata is small next to blobs (a
  million changesets is a few GB), so this is minutes, not hours. For metadata
  too large for that, use Postgres base backups and WAL archiving for the
  metadata half (and see "Blobs protected by the platform" for the blobs).
- **Blobs protected by the platform.** If the bucket already has versioning or
  cross-region replication, take `backup --no-blobs`: only the snapshot and the
  manifest are written, and the check runs against the source blobs. Once the
  platform's copy has caught up, run `backup-verify --blobs-from URL` against
  it: that is the proof the two match.
- **Scratch space.** Tools never open `meta.db` in place (the medium may be
  read-only, and opening would change the file the manifest hashed). The check,
  `backup-verify` and `restore` work on a temporary copy of it under
  `$TMPDIR`, so point `TMPDIR` at a disk with room for the metadata.
- **Two runs at once** write separate snapshots and share the pool safely. A
  directory under `snapshots/` without a `manifest.json` is an interrupted
  run: it is ignored and can be deleted.

### Schedule, retention, RPO and RTO

A daily run is a reasonable start; run it from cron on a host that can reach
both stores. Cron starts jobs without the server's settings, so each line goes
through [`leep-env`](DEPLOY.md#subcommands-and-a-first-client):

```cron
# `sudo crontab -u leep -e`
PATH=/usr/local/bin:/usr/bin:/bin
# 02:10 daily: take a backup; Sundays 05:20: re-read the pool and check it against the newest snapshot
10 2 * * *  leep-env leep-server backup --out /backups/leep --metrics-file /var/lib/node_exporter/textfile/leep_backup.prom
20 5 * * 0  leep-env leep-server backup-verify --from /backups/leep --rehash
```

- **`--no-check` needs a `backup-verify`.** `restore` refuses a snapshot taken
  with `backup --no-check` until a `backup-verify` of that snapshot has passed
  (or with `--accept-failed-check`). `backup-verify` checks the newest snapshot
  unless given `--snapshot`, so a weekly one proves one snapshot in seven:
  with `--no-check` every night, run it after every backup. If the backup used
  `--blobs-to URL`, give both `backup-verify` and `restore` the same
  `--blobs-from URL`: the proof covers only the blobs it checked.
- **RPO** (data you can lose): everything landed after the newest sealed
  snapshot's instant (`snapshot_taken_at` in the manifest), so the backup
  interval plus the duration of the run is the worst case. The ref log shows
  what was landed after the instant if the source survives. For an RPO of
  minutes, back up more often (an incremental run on a store with little new
  content is cheap), or use Postgres WAL archiving for the metadata and the
  bucket's versioning for blobs.
- **RTO** (time to restore): the time to copy the pool to the target plus the
  time to load the metadata (one transaction), plus `verify` if you run it. The
  drill measures both on your data; figures from a modest store are in
  [PERFORMANCE.md](PERFORMANCE.md). Blob bytes over your network dominate on
  large stores.
- **Packed sources** (ADR 0039). When the source and the pool both keep
  packs (filesystem or `s3://`), `backup` copies each new pack and its
  index as files, checked against the hash the index records, then copies
  the loose objects one by one as before. The pool stays about the size of
  the packed source, and an unchanged store copies nothing. A pool pack that
  the source merged away is deleted once other pool packs hold every object
  it held (`packs_pruned` in the manifest). Objects GC deleted at the source
  stay in the pool, as they do loose: an older snapshot may need them once
  the changeset sweep runs (issue #155), and the pool cannot tell which
  snapshots its operator still keeps. When a repack at the source (a
  consolidation, ADR 0107, or `repack --full`) dropped such objects, the
  backup copies the ones only the old pool pack holds, decoded and checked,
  into a small pool pack of their own (logged as "kept in N new pool
  pack(s)"), then deletes the old pack, so the pool grows by the deleted
  objects, not by a copy of the packs per repack. Pool packs that carry
  tombstones (written before issue #155) are left as they are. A pack
  the source replaced while the backup ran is found by listing the
  source's packs again, so its objects are not copied loose. `restore` copies the packs back
  first, so a packed store restores packed. Pools from before this change
  (all loose) restore as they always did; later backups add packs beside
  their loose objects.
- **Retention.** A snapshot directory is self-contained apart from the pool, so
  deleting old directories under `snapshots/` is safe. The pool is shared and
  its set of objects only grows: to reclaim space, start a new pool (`--out` a new directory) every
  few months and delete the old directory once its newest snapshot is older than
  your retention. Keep at least the last few snapshots and one that is a few
  weeks old: a corruption noticed late is only recoverable from a snapshot from
  before it.

### Restoring

```sh
leep-server restore --from /backups/leep                     # the newest sealed snapshot, by its manifest's time
leep-server restore --from /backups/leep --snapshot 20261016T021000Z
leep-server restore --from /backups/leep --blobs-from s3://my-backups?region=us-east-1
```

`restore` writes to `--meta` and `--blobs`: the new, empty stores. Procedure
after losing the stores:

1. Provision empty stores: a new Postgres database (any name; the server
   creates the tables) or an empty path for SQLite, and an empty directory or
   bucket for blobs.
2. Restore the configuration files (tokens, signing keys, policy).
3. Run `leep-server restore --from DIR` against them, with the same
   `LEEP_META`/`LEEP_BLOBS` the servers will use. It checks the manifest, the
   file's BLAKE3 and the schema version, copies the missing blobs, loads the
   metadata in one transaction, and runs the closure check on the result. Exit
   `0` means done and clean.
4. Run `leep-server verify --full --rehash` (optional but recommended; it also
   recomputes derived data).
5. Start the servers. Clients with work that landed after the snapshot find
   their refs behind: they `leep sync` and land again. A working copy whose
   base is a changeset made after the snapshot cannot sync (exit 4, not
   found): it needs a new `leep init`, with its uncommitted files copied over
   by hand. The ref log continues from the snapshot's last entry.

**A git mirror after a restore.** Start it with a new, empty work dir. Its
old work dir maps git commits to changesets made after the snapshot, which
the restored store does not hold: the server refuses to move a ref to one
(404 naming it), and the mirror reports that error, says to use a new work
dir, and moves nothing. With
a new work dir, `leep-git mirror run --import` brings every land since the
snapshot back from git as new changesets: their content, author, date and
message, and the ref's tree. Lost for good are everything that names a
changeset id from that window: the ids themselves, the notes and reviews of
those changesets, the ref log (one entry for the import), other refs based
on them, and the working copies above. The old work dir can go once the new
one has caught up.

**Write guards (ADR 0128).** In the transaction that loads the metadata,
`restore` first removes the review guard of the target, whether `index-reviews`
or an operator set it there before, and sets it again at the end only if the
backup records the feature `review-by-changeset`. So a restore never fails on
the guard, and the restored store is guarded exactly when its index is in use.
A backup's own `meta.db` carries the guard the same way.

Refusals, which are the point:

| Message | Meaning | What to do |
|---|---|---|
| `destination metadata store is not empty` | The target database has data; it is found out without migrating it or creating a schema, so a database of an older version is not migrated (an SQLite file in WAL mode may still get its side files or a checkpoint from being opened) | Restore into a fresh database; `--force` deletes what is there, in the same transaction, only after you have stopped every server that uses it |
| `destination blob store is not empty` | Blobs already there | `--resume` continues an interrupted restore (metadata must still be empty); `--force` allows it anyway |
| `newer than this server (vN)` | The backup's schema is newer than this binary | Restore with the newer `leep-server` (ADR 0023); never edit the backup |
| `does not match its manifest` | `meta.db` was damaged or replaced | Use another snapshot |
| `closure check failed` / `was skipped` | The backup was sealed with problems, or without a check, and no `backup-verify` of it against these blobs passed since | Run `backup-verify` with the same `--from`, `--snapshot` and `--blobs-from`, then restore again; use another snapshot; or `--accept-failed-check` after reading the problems |
| `manifest format N` | Written by a newer Leep | Use a newer `leep-server` |
| `snapshot manifest(s) that cannot be read` | A sealed snapshot's `manifest.json` is damaged, so which snapshot is newest is not known; the newest readable one is named | Pass `--snapshot` with the one to restore, after looking at the damaged one |
| `holds no blobs` | The blob source (the pool, or `--blobs-from`) is empty or does not exist, but the backup copied blobs; nothing was restored | Pass `--blobs-from` with the store that holds the blobs |
| `fewer than the N it held` | The pool lists fewer objects than it held when the snapshot was taken; it keeps every object it was given (packs may be pruned, their objects are kept in other packs), so objects were lost from it | Restore with `--blobs-from` from another copy; or `--accept-failed-check` to load the metadata anyway, and read the check that follows |

An older schema is not a refusal: it is migrated on a scratch copy and loaded
(ADR 0023), so a backup from before an upgrade restores into the new version.
A restore interrupted by a crash leaves the metadata empty (it is loaded last,
in one transaction), so run the same command again with `--resume`. One
interrupted after the load, in its closure check (`restore: checking the
restored stores`), leaves the metadata in place, and `--resume` refuses it
(`destination metadata store is not empty`): run `verify --full --rehash`
on the stores, which checks the same and more, or restore again with
`--force`.

A backup can be restored into the other metadata backend: a snapshot taken
from Postgres loads into SQLite and the other way round. That is also the
supported way to move between them.

After a restore, filesystem blobs have the restore time as their modification
time, so GC's `--grace` window starts again: nothing is deleted for a day.

### Checking a backup without restoring it

```sh
leep-server backup-verify --from /backups/leep               # newest snapshot: file hash, then every blob it names
leep-server backup-verify --from /backups/leep --rehash      # also re-read and re-hash the blobs
```

Exit `0` clean, `1` problems (with the first ones named), `2` could not run. Run
it after copying a backup elsewhere, after a `--no-blobs` run, and from cron
against the backup directory: bit rot in the pool shows up here, not during the
disaster. A pass is recorded beside the manifest (`verified.json`), so
`restore` accepts a snapshot whose own check was skipped, though not with
`--no-check`: a pass says what the pool held then. Each run withdraws the earlier
pass before it checks. On a medium it cannot write to it still exits `0`, with a
warning, or `2` if an earlier pass there cannot be withdrawn. Without `--rehash`
it checks that every blob is there, not its bytes; `restore` hashes what it
copies.

### The restore drill

Do this on a schedule (monthly is a good start, and after every Leep upgrade),
on a scratch host or the same host with throwaway stores. It is the
`crates/leep-e2e/tests/backup.rs` test done by hand against your real backup,
and the only way to know the backup works. Run it in a shell of the server's
user (`sudo -u leep bash`, then `cd`), not through `leep-env`: the drill must not
see the real stores or the tokens file. That user needs a writable `/scratch`.

```sh
# 1. Restore the newest backup into scratch stores, never the real ones.
export LEEP_META='sqlite:///scratch/drill/meta.db?mode=rwc'     # or a scratch Postgres database
export LEEP_BLOBS=file:///scratch/drill/blobs
leep-server restore --from /backups/leep --rehash               # exit 0, "result: restored"

# 2. Full verification of the restored stores.
leep-server verify --full --rehash                              # exit 0, "result: clean"

# 3. Serve it and ask questions.
leep-server --listen 127.0.0.1:7071 &
export LEEP_SERVER=http://127.0.0.1:7071
leep refs                                                       # every tip in manifest.json "refs"
leep log main -n 20; leep blame main some/file; leep search 'a known string' --rev main
leep init /scratch/drill/wc && cd /scratch/drill/wc && leep checkout main   # a fresh checkout
```

Pass criteria: `restore` and `verify` exit 0; `leep refs` equals the manifest's
`refs`; the checkout has the files you expect; the time from step 1 to step 2 is
your measured RTO. Record the date and the time. Then delete the scratch
stores. If any step fails the backup you tested is not good: take another,
keep the failed one for diagnosis, and find out why before the next run.

### Alerts

`backup --metrics-file` writes node_exporter text-file metrics (the file must be
named `*.prom` in the directory node_exporter's textfile collector reads). The
rules are in [Suggested alerts](#suggested-alerts), each with a runbook:

| Alert | Fires when | Runbook |
|---|---|---|
| LeepBackupStale | `leep_backup_last_success_timestamp_seconds` is older than twice your interval, or absent (never succeeded, or the metric is not collected). A run that exits 2 writes nothing, so this is how it shows | [LeepBackupStale](RUNBOOKS.md#leepbackupstale) |
| LeepBackupCheckFailed | `leep_backup_last_run_ok == 0`: the newest snapshot was sealed but its closure check found problems, so it is not restorable | [LeepBackupCheckFailed](RUNBOOKS.md#leepbackupcheckfailed) |
| LeepBackupSlow | `leep_backup_duration_seconds` averages over 1.5 times last week's and over 10 minutes | [LeepBackupSlow](RUNBOOKS.md#leepbackupslow) |
| LeepBackupVerifyFailed | the weekly `backup-verify` exited non-zero or has not passed in 9 days (cron wrapper metric) | [LeepBackupVerifyFailed](RUNBOOKS.md#leepbackupverifyfailed) |
| LeepRestoreDrillOverdue | no passing drill in 35 days (cron wrapper metric) | [LeepRestoreDrillOverdue](RUNBOOKS.md#leeprestoredrilloverdue) |

Leep exports no metric for `backup-verify`, the drill or `gc`; the
[cron wrapper](RUNBOOKS.md#cron-wrappers) turns a job's exit status into
metrics for them (and [LeepGcStale](RUNBOOKS.md#leepgcstale)). Alert on free
space where `--out` lives too ([LeepDiskSpaceLow](RUNBOOKS.md#leepdiskspacelow)).
The backup metrics (`last_run_timestamp`, `snapshot_timestamp` (the recovery
point), `duration`, `check_problems`, `changesets`, `blobs_copied`,
`blob_bytes_copied`) are listed in ADR 0026.

A run is ok (`leep_backup_last_run_ok 1`, last-success time advanced) when it
sealed and its closure check, if it ran, found nothing. `--no-check` skips the
check by choice, so it is not a failure: `leep_backup_last_run_checked` is 0
instead, and `restore` refuses that snapshot until a `backup-verify` of it
passes, unless given `--accept-failed-check`. If your backups skip the check, the weekly
`backup-verify` ([LeepBackupVerifyFailed](RUNBOOKS.md#leepbackupverifyfailed))
is what proves them; if every backup must be checked, alert on
`leep_backup_last_run_checked == 0` too (the comment on LeepBackupCheckFailed
shows how).

The gap to know about: a deployment whose backups all use `--no-check` gets
neither LeepBackupStale nor LeepBackupCheckFailed, yet `restore` refuses every
one of those snapshots (`this snapshot's closure check was skipped`) that no
`backup-verify` has passed, without `--accept-failed-check`.
`leep_backup_last_checked_success_timestamp_seconds` moves only when the check
ran and passed, so it is the age of the newest snapshot restore accepts
without a `backup-verify`; point LeepBackupStale at it if that is the recovery point you
promise, or check a snapshot now and then without `--no-check`.

## Crash and fault tests

Two suites check what happens when stores fail and processes die (ADR 0021).
Neither is needed to run Leep; run them after changing `land`, GC, a store
backend or the ref log, and for longer when hardening a release.

**Fault sweeps** (in-memory stores, a few seconds). Seeded; a failure prints
its seed.

```sh
cargo test -p leep-derive fault_tests                      # 25 seeds
LEEP_FAULT_SEEDS=500 cargo test -p leep-derive fault_tests # seeds 1..=500
LEEP_FAULT_SEED_START=2001 LEEP_FAULT_SEEDS=500 cargo test -p leep-derive fault_tests # seeds 2001..=2500
LEEP_FAULT_SEED=137 cargo test -p leep-derive fault_tests  # replay one seed
```

The `Fault sweeps` workflow runs every seeded sweep nightly on a new block
of 1,000 seeds, so the seeds covered keep growing; its run summary names the
block. A failure names its seed: replay it with `LEEP_FAULT_SEED`.

**Crash test** (real `leep-server` and `leep` binaries, SIGKILL). It needs
the binaries built first, and runs the Postgres variant when
`LEEP_TEST_POSTGRES_URL` is set:

```sh
cargo build --workspace
cargo test -p leep-e2e --test crash -- --nocapture                    # about 20 minutes
LEEP_CRASH_ROUNDS=40 cargo test -p leep-e2e --test crash -- --nocapture   # long run
LEEP_CRASH_SEED=12345 LEEP_CRASH_ROUNDS=9 cargo test -p leep-e2e --test crash
```

| Variable | Default | Meaning |
|---|---|---|
| `LEEP_CRASH_ROUNDS` | 3 | SIGKILLs of the server per backend. Rounds cycle through three scenarios (offline GC, `gc collect` killed mid-run, a fenced GC beside live traffic), so use a multiple of 3. Roughly 7 to 10 seconds per round, longer as history grows. |
| `LEEP_CRASH_SEED` | fixed | Seeds the kill delays, each agent's workload and which requests hang up. |
| `LEEP_CRASH_AGENTS` | 6 | HTTP agents; two `leep` CLI agents always run too. |
| `LEEP_CRASH_REAL_LEASE` | unset | Set to `1` to wait out the 60 s lease a killed `gc` or server leaves (gc, derived segments) before the next run takes it, as a cron job after a crash would. Unset, the tests mark that dead process's lease expired at once, which the next run handles the same way; the wait adds about 40 minutes to the crash tests. For the nightly soak job. |

Besides the default rounds it runs them with the automatic delta repack
and the automatic changeset compaction (ADR 0100, ADR 0101) set to run all
the time, and kills a server inside a compaction pass at a fixed point
(`--debug-compact-pause-after`): the store must verify with rows of both
encodings, and the next server must finish the pass.

After every kill the test also runs `leep-server verify` against the store, and at the end `verify --full --rehash` (see "Verify and repair"), so a kill that left a derived row wrong, or a ref log that no longer replays, fails the run.

The seed fixes the plan, not the interleaving of threads and processes, so a
failure usually, but not always, reproduces from its seed. A failure message
names the backend, the seed and the round, then the invariant that broke
(`[postgres seed 0x7 round 4, after killed collect] ...`); the server's log is
in the test's temporary directory (`server-*.log`), which is removed when the
test ends, so rerun with the seed and read the output of the failing round.

**Repack** (ADR 0029, ADR 0039). `cargo test -p leep-store pack_tests` aborts
a full and an incremental repack at every step
(`a_repack_killed_at_any_step_leaves_a_readable_store`,
`an_incremental_repack_killed_at_any_step_leaves_a_readable_store`) and
checks every object still reads before and after the next repack;
`cargo test -p leep-e2e --test repack` SIGKILLs the real `leep-server repack`
while it writes, after it publishes and during its cleanup, and checks that
log, blame, search and show answer the same and `verify --full --rehash` is
clean. Run both after changing the pack format, the filesystem store or GC.
`cargo test -p leep-store objpack_tests` does the same for object stores
(ADR 0040) over the in-memory and local-filesystem `object_store` backends:
the kill sweep, GC deletes and a rescue racing the cleanup, and readers
holding indexes of deleted packs; `cargo test -p leep-server --test
repack_object` runs GC against a packed object store. Run them after
changing the object store backend.

**Git mirror** (ADR 0046). `cargo test -p leep-git --test mirror` drives
the mirror against in-memory stores and local bare repositories.
`cargo test -p leep-e2e --test mirror` runs the real binaries:
- follow and import, including the diverge-and-merge flow;
- a seeded SIGKILL sweep over export, import and diverged rounds
  (`LEEP_MIRROR_KILL_ROUNDS`, default 12, and `LEEP_MIRROR_SEED`);
- an abort at each named step (`LEEP_MIRROR_CRASH_AT`): mid-export, after
  the export, after a push whose answer is lost, after an import, after its
  land, and after a diverged push;
- with `--on-divergence merge --land-branches` (ADR 0049): a clean merge, a
  conflicting divergence reported, land branches landing and conflicting, a
  kill sweep that also pushes land branches, and an abort after the
  remote's side is imported, after the merge, after it lands, after its
  push, and after a land branch is imported, landed and deleted;
- agents landing while a person pushes to git, in both modes; the merging
  mode converges with no merge in git.

After each test, every changeset on Leep's main has exactly one commit on
the remote, the remote's reflog shows only fast-forwards, and the trees
match. Run them after changing the mirror, the git bridge's commit format or
ref CAS.

**Leftovers after a real crash.** A killed filesystem blob store can leave
`.tmp-*` files in its shard directories. Nothing reads or lists them, and
nothing removes them; delete those older than the request timeout if the
space matters:
`find /var/lib/leep/blobs -path '*/packs' -prune -o -name '.tmp-*' -mmin +60 -delete`.
A killed repack leaves `.tmp-*` files in `packs/` and `.repack-*` files in the
shard directories; leave them, the next sweep deletes the first, and a
server's first sweep after it starts (or the next repack) puts the second
(whole objects) back.

**Lazy-read sweep** (ADR 0069). A tree created without its nodes is read
by deriving them from the changesets of the walk's scope; a read outside
the right scope works only while the caches still hold what built the
tree, so ordinary tests never see it miss. `scripts/lazy-read-sweep.sh`
runs the leep-derive and leep-server tests with every create lazy
(`LEEP_TEST_LAZY_CREATE=1`) and the caches emptied before every read from
the blob store (`LEEP_TEST_FORGET_LAZY_TREES=log`), records each read site
that then finds nothing (its walk's scope size and stack frames) and goes
on with the node, so one run finds every site. It fails on a site no line
of `scripts/lazy-read-sweep/allow.txt` allows, and on a failed test. A
line allows a site by the exact name of the function that does the read
(the innermost frame that is not read machinery, which the file lists
too), so a new read in a function its callers reach still shows. The
grain is the function: a second read added in an allowed function's own
body (in `derive_tree_with`, say) is allowed with it.
`LEEP_TEST_REQUIRE_SCOPE` fails an unscoped read before it can be logged,
so the script refuses to start with it set. Which sites a run logs
can move a little between runs (a miss that cannot go on returns an
error, and what follows depends on test order), so run it again before
adding a line for a new site. The tests in `eager.txt`
assume stored trees and run in a second pass without forced lazy
creation; `skip.txt` lists the tests it leaves out, each with why, and
`#[ignore]` tests do not run either. A
name in either that is not a test fails the run, as does a second pass
that ran fewer tests than `eager.txt` lists. Memory stores only, about an
hour on 8 cores; `LEEP_SWEEP_BUILD_TIMEOUT` bounds the listing, which
builds the tests (default `1h`), and `LEEP_SWEEP_TIMEOUT` each pass
(default `2h`). Build without debug info (`CARGO_PROFILE_DEV_DEBUG=0`,
`CARGO_PROFILE_TEST_DEBUG=0`): the frames then come from the symbol
table, with their paths, as `allow.txt` names them. `line-tables-only`
names functions without their paths; the script sees that from one test
before the passes and stops.
The Lazy-read sweep workflow (`.github/workflows/lazy-read-sweep.yml`)
runs it every night, and by hand from the Actions tab, never on a push; it
is not a required check. A failed night keeps the `--keep` directory as
the artifact `lazy-read-sweep-<run>`: `unlisted` names the sites no line
allows, `sites` every site logged, `lazy.log` and `eager.log` the tests.

```sh
scripts/lazy-read-sweep.sh --keep /tmp/sweep   # sites.log, lazy.log, eager.log kept
```

`LEEP_TEST_FORGET_LAZY_TREES=1` instead fails the first such read with its
backtrace, for one test at a time.

## Soak tests

`leep-soak` (ADR 0022) runs a swarm of simulated agents against a real
`leep-server` for as long as you ask, checks invariants all the way through,
and records performance and resource trends. Run it before a release, after
changing `land`, GC, derived data, a store backend or the request limits, and
for a long time when hardening. CI runs it weekly for 30 minutes
(`.github/workflows/soak.yml`, also on demand from the Actions tab), and
`cargo test` runs a ten-second version (`leep-e2e`, `soak_smoke`) so it keeps
working. For load rather than endurance, `leep-swarm` drives thousands of
simulated agents with think time, reads and hot files against servers you
start yourself, and checks history for double lands at the end
(PERFORMANCE.md, "Many-agent workload"). For many clients changing the
same line of one file, `leep-contend --clients 256 --hot 0.1` makes and
lands changes in a loop against a server you start, redoes each change
that conflicts on the head it lost to, and reports per kind of change the
time to land, the clients with no land in the window and the server's
batch figures, then checks that every landed change is on the ref once
(ADR 0157; `--kind region` and `--kind mixed` for clean merges beside the
line). To see what agents are told about each
other's work before they land (sessions, notices, context packs), run the
twenty-agent coordination demo, `scripts/demo-coordination.sh`
([DEMO-COORDINATION.md](DEMO-COORDINATION.md)).

```sh
cargo build --release --workspace    # leep-soak starts leep-server and leep from its own directory
export LEEP_SOAK_POSTGRES_URL=postgres://postgres:leep@127.0.0.1:5432/postgres
target/release/leep-soak                                    # smoke: 2 minutes, 50 agents
target/release/leep-soak --duration 1h --out soak-1h        # one hour
target/release/leep-soak --duration 8h --chaos --chaos-restarts 12 --gc-interval 10m --out soak-8h
target/release/leep-soak --duration 30m --rate-limit 5 --rate-burst 10 --max-concurrent 8   # limits pressure
target/release/leep-soak --duration 10m --seed 0x2a --out replay   # the plan of an earlier failure
```

The soak's server runs derived segments (ADR 0104) in `--derived-segments
retire` with small limits and a pass every 5 s (`--derived-segments build`
or `off` to change it); a run of a minute or more fails unless passes
sealed segments and, in `retire`, deleted rows. Deleted rows are asked
for only when one server process lived 240 s: a row retires once the
process has seen its segment live for 120 s, and a restart starts that
clock again. With `--chaos` the restarts split the run into
`--chaos-restarts` + 1 shares, moved by up to a fifth of a share each, so
the longest-lived process lives at least a share less the restarts' own
time (others may live less). A chaos
run counts for this check from (`--chaos-restarts` + 1) x 240 s plus
about 30 s for each restart: 22 minutes with the default 4 restarts, 58
with 12. A shorter one says "retirement NOT JUDGED" and why in its
summary, and passes that part. Live segments are counted from the
newest process that finished a pass (only one sets the gauge), with a
note when that is not the last: a process stopped mid-pass leaves its
lease for up to 60 s, and the next one's passes end busy until then. A
last process that lived 90 s without a finished pass fails, as does one
that lived 90 s and answered no scrape.

It creates a throwaway Postgres database in the admin URL (`--postgres-url`,
`LEEP_SOAK_POSTGRES_URL`, else `LEEP_TEST_POSTGRES_URL`; `--sqlite` or no URL
means SQLite), puts blobs in a directory, starts `leep-server` with
metrics, tokens (one per agent), trusted signing keys and a review policy on
`release`, and drops the database and the directory when the run passes.
Tokens and signing keys come from a random secret made for each run, not
from `--seed`, which the report prints and CI sets to the public run
number; set `LEEP_SOAK_TOKEN_SECRET` to make a run's tokens reproducible.
After a failure it keeps both (the report names them) so you can start a
server on them and look; its `work` directory is cleared when the same `--out`
is used again. Use `--server URL --token T` to soak a server you
run yourself; give it `--metrics-url`, `--pid`, `--meta` and `--blobs` to get
resource trends and GC, otherwise those parts are skipped (chaos and the
release flow need a server the harness started). If that server's `main`
already holds a history (an imported git repository, say), add
`--seed-on-existing`: the synthetic files land on top of it under `src/`,
`docs/` and `assets/`, so the swarm measures lands, reads and GC at that
history's depth.

| Flag | Default | Meaning |
|---|---|---|
| `--duration` | 2m | How long the swarm runs; setup (about ten seconds) and the final checks come on top |
| `--agents`, `--cli-agents` | 50, 2 | Agents using the HTTP API; agents driving real `leep` processes |
| `--think` | 6s | Mean think time of an agent between iterations (heavy-tailed) |
| `--seed` | 1 | Seed of the workload plan; the report shows it |
| `--files` | 3000 | Files in the synthetic repository |
| `--request-timeout` | 8s | The server's `--request-timeout`; the GC fence is derived from it (1.5 times it plus 2 s) |
| `--gc-interval`, `--derive-interval` | duration/3 (60 s to 30 min), duration/8 (30 s to 10 min) | Pause between fenced GCs, and between `derive-search main` warmups; 0 disables |
| `--backup-interval` | off | Pause between `leep-server backup` runs beside the swarm; each must seal with a clean check. With it, the run ends with a quiet backup that is restored into scratch SQLite and file stores and verified (`--full --rehash`), whatever the source backend (ADR 0026). Violations are reported under `backup` and `restore` |
| `--min-backups` | 0 | Keep the swarm running past `--duration` until this many backups beside it have sealed, for at most `--max-overrun` (default 2m); for short runs on slow machines |
| `--chaos`, `--chaos-restarts` | off, 4 | Restart the server, SIGTERM for two in three and SIGKILL for the others |
| `--rate-limit`, `--rate-burst`, `--max-concurrent` | off | Passed to the server per token. The `leep` agents' tokens are exempt: a checkout is thousands of reads (see Request limits above) |
| `--cache-mib` | 32 | The server's blob cache. Keep it small: a cache still filling looks like a leak |
| `--derive-cache-mib` | 64 | The server's `--derive-cache-bytes`. Small for the same reason, and so reads meet evicted trees and index rows |
| `--no-policy` | off | No tokens, signatures or review (then limits apply per address) |
| `--check-interval`, `--sample-interval` | 20s, 10s | Invariant rounds; metric and resource samples |
| `--stall-timeout` | 120s | An agent with no progress for this long is a deadlock |
| `--max-land-p99` | 5s | Client-side p99 of land requests, whatever their answer (a 409 or 503 waited for counts), and on its own row of `leep land` runs, the lands of a CLI soak. Each run is timed from its own start, so the harness's pauses between runs are not in it; the command's own resends are, as a user waits for them: a land the server did not admit is sent again after its `Retry-After` (see [Land admission](#land-admission)). The server the soak starts refuses a land only when it would wait in its queue longer than `--land-queue-seconds` (15 s by default), already over this limit, so the one limit fits both rows. Requests and runs that overlapped a restart, or the 3 s after one, are left out and counted in the row's note; a row whose agents ran but have nothing left to judge says "not judged" |
| `--max-rss-slope-mib-h`, `--rss-min-window-secs` | not judged, 300 | The RSS slope over the second half is reported; it fails the run only when this is set. Set but not judged (restarts, too short a window), it is a warning. The window is also the shortest the held-memory bound is judged over |
| `--max-rss-over-bounds-mib` | 384 | Most the server's RSS at the end may exceed its bounded parts: every derive cache's limit and the derived segment indexes from its gauges (what they held at the start, and no more than `--max-index-kib-per-land` for each land since), what the batch frame cache and the pack indexes hold by their gauges (`leep_batch_frame_cache_bytes`, `leep_blob_pack_index_bytes`), plus `--cache-mib`, the 64 MiB pack cache and the 64 MiB the malloc trim waits for (a pace, not a bound: fragmentation can hold more). Judged on a sample from the last three sample intervals of the run; not judged against a server without the cache limit gauges, and the summary says so |
| `--max-held-kib-per-land` | 24 | Leak bound on what the server holds outside its bounded caches (`leep_malloc_bytes{state="used"}` less the derive, blob and pack caches), per acknowledged land over the second half. Per land because indexes of history grow with it. Not judged without the malloc gauge (Linux with glibc only), and the summary says "NOT JUDGED" with the reason |
| `--max-held-mib-h`, `--held-slope-min-window-secs` | 160, 1800 | The same memory's growth per hour at its floor over the second half (below): the smallest value in each full 10-minute window, and the steepest line fitted through those floors from any window on to the last, over at least three windows. Judged when that half is at least 30 minutes long and holds three full windows, as an hour-long run's does. The report names the minute that fit starts at and gives, as information, the fit through every window's floor and the slope over all samples that was judged before. Hour-long runs at 50 agents read 110 to 130 MiB/h with that slope |
| `--max-index-kib-per-land` | 3 | Most the part of that memory that is derived segments (`leep_derived_segment_index_bytes`, `_merged_bytes` and `_state_bytes`) may grow per acknowledged land over the second half. It grows with the repository by design: an hour-long run read 2.1. The figure swings with the table of files and tree nodes that search retention keeps, whose memory doubles at once when it is full: 1.4 to 2.2 over shorter stretches of that run |
| `--max-held-rest-mib-h` | 120 | Most the rest of it may grow per hour at its floor over the second half, figured and judged as `--max-held-mib-h`. Three hour-long runs with `--think 10s` read 77 to 93 MiB/h with the slope over all samples |
| `--max-blob-store-ratio`, `--auto-repack-max-age` | 0.9, 2m | Most `leep_blob_store_size_ratio` (blob store bytes over the bytes they hold) in the second half, after the server's first automatic delta repack (not judged if none ran): the repack keeps up (ADR 0101). The second is passed to the server so the repack runs within a short soak |
| `--baseline`, `--max-regression` | none, 1.5 | Compare p99 and throughput with an earlier `report.json` |
| `--no-fail-fast` | off | Keep running after the first violation: the agents go on, and so do the invariant rounds, each checking again |
| `--final-step-timeout` | from the changesets | Longest each final step may run: the last check, verify, the final backup and its restore. Unset, it follows the changesets in the store when the swarm stops (below); given, it wins. Past it the step is killed, after `pg_stat_activity` (on Postgres) and two stack dumps a minute apart (`eu-stack` or `gdb`, when installed) go to `final-<step>-*`, in at most 5 minutes; the run fails with `final_step_timeout` |

**Size `--think` to the machine.** Lands to one ref are replayed one after
another in the server (in batches, ADR 0032), so a ref takes only as many lands
per second as one replay costs. On the
4 vCPU machine of `docs/PERFORMANCE.md` that was about 6 per second with p99 near a
second (measured before batching), which 50 agents with the default 6 s think time offer. Agents that offer
more only queue: land latency becomes about the number of agents times the
service time and the p99 bound fails, which says the offered load was wrong,
not that Leep regressed. Watch `land_lock_wait_mean_ms` against
`land_duration_mean_ms` in `server_metrics`; if the wait is most of the
latency, lengthen `--think` (or drop agents; the workflow uses 10 s). Shorten it,
on purpose, to measure saturation. A land also costs more the further behind
main its stack is (ADR 0022), so the workload keeps a branch for only a few
iterations; an agent that sits on work for minutes will see slower lands than
the report.

**Why the RSS slope is not judged.** Within a run of hours the server's
caches are still filling: the byte-bounded ones as reads reach older
history, and those bounded by entries (ancestry, skiplists, the origins of
unstored trees) over hours to a day. RSS grows while they fill, 225 MiB/h
in an hour-long run with the default caches and the malloc trim on, and
the old bound of 64 MiB/h failed every such run without a leak. Two checks
replace it, on memory outside the caches (malloc in use less what the
caches count, so neither caches filling nor freed memory malloc keeps moves
it): its growth per land (`--max-held-kib-per-land`) and per hour
(`--max-held-mib-h`, and `--max-held-rest-mib-h` without the segment
indexes, which have a limit per land); and RSS at the end against the sum of the bounds
(`--max-rss-over-bounds-mib`), which catches memory the caches' own
accounting misses. Set `--max-rss-slope-mib-h` to judge the RSS slope
again, for a run long enough that the caches are full.

**Growth per hour is judged at the floor.** Segment passes, repacks and
search retention lift the memory outside the caches for seconds to
minutes, and some run every minute, so a line fitted through every sample
of the second half was decided by where those peaks fell, late in the run
most of all. The two limits per hour (`--max-held-mib-h`,
`--max-held-rest-mib-h`) judge the floor instead: the smallest value in
each full 10-minute window of the second half, and the steepest line fitted through those
floors from any window on to the last, over at least three windows. A last
window that the run's end cuts short by more than two sample intervals is
left out, and so is a window with fewer than half the samples it should
hold (failed scrapes, a server that came up late in it), whose one sample
may be a peak. A leak that starts late in a run then shows at its full
rate, where one fit over the whole half spreads it over windows that had
none. What it cannot do:
- A leak that starts in the last 30 minutes of a run can be missed: fewer
  than three windows lie after its start.
- With three windows only, as in an hour-long run, a long pass that lifts a
  whole window's floor moves the figure more than in a longer run.
- Memory that grows only in the peaks, with passes that take more each
  time while the floor stays, is not seen by these two figures; the check
  of RSS at the end against the bounds (`--max-rss-over-bounds-mib`) is
  what would notice it.
- The weekly run in CI (30 minutes by default) is too short for these two
  figures to be judged, as it was before: its second half is 15 minutes,
  and the report says "not judged" with the reason.
The slope over all samples and the fit through every window's floor stay
in the report and the summary as information (`information` in the two
rows per hour of `thresholds`, and `held_fit`).

What each catches, for a steady leak at the workflow's load (50 agents,
about 13,000 lands an hour), from hour-long runs, read with the slope over
all samples, before the floor was judged:

| Check | Runs read | Limit | Smallest leak it fails |
|---|---|---|---|
| Held per land | 8 to 10 KiB | 24 KiB | about 180 to 200 MiB/h |
| Held per hour | 110 to 130 MiB/h | 160 MiB/h | about 30 to 50 MiB/h |
| The same without segment indexes | 77 to 93 MiB/h | 120 MiB/h | about 25 to 45 MiB/h |
| Segment indexes per land | 2.1 KiB | 3 KiB | about 10 MiB/h, in those indexes |
| RSS over the bounds at the end | -20 (default caches) to 315 MiB (`--derive-cache-mib 64`) | 384 MiB | about 70 to 115 MiB/h in an hour with the small caches; the leak times the run's length must pass the headroom |

Most of the 110 to 130 MiB/h is caches bounded by entries filling and
indexes that grow with history (Memory per process). That did not end
within three hours: the one run of that length (`--think 6s`, 21,600 lands
an hour) grew by 214, 152 and 148 MiB/h in its first, second and third hour,
9.7, 7.3 and 6.8 KiB a land. It failed the limit per hour, with 176 MiB/h
over its second half, and ended 789 MiB over its RSS bounds of 272 MiB. A
second run, of the same load on a server without one of the first's changes,
stopped at 9,371 s for another reason and had grown alike: 179 MiB/h and
8.6 KiB a land over its second half, against 176 and 8.2. Both servers,
builds of 27 December 2026, still kept the land queue of every ref and up to
100,000 sessions' notices, which explains part of it; no run that long has
been made since. A longer run than an hour, or a faster one than the
workflow's, may therefore fail these limits: read `held_fit` and
`rss_ceiling` in its report before changing one.

The figures above were read while the byte-bounded caches counted their
values only. Their entries' map slots, `Arc`s and malloc's rounding then
showed as held: in a run of 20,000 lands of small changes, heap profiles put
the blob, pack and path-history caches at 1.4 to 1.7 times their gauges,
about 52 of the 73 MiB held grew between 10,000 and 20,000 lands. The caches
charge that now, so a run reads less held and more in the caches; the limits
were not changed.

### Reading the report

**The final steps' limit follows the history.** `verify --full --rehash`
reads every changeset in the store, so its time grows with the run, and a
little faster than the count: on 8 vCPUs with the default blame budget,
25.2 ms a changeset at 6,551 and 30.1 ms at 19,532 (`docs/PERFORMANCE.md`,
"A soak store"). When the swarm stops, the soak counts the rows of the
store's `changesets` table and gives each final step four times what that
verify is expected to take (22.75 ms a changeset plus 0.377 ms for each
1,000 changesets in the store, fitted to those two), and at least 10
minutes: 11 minutes for 6,551 changesets, 24 for 13,148, 39 for 19,532,
6 hours 43 minutes for 100,000. Four times leaves room for a runner half
as fast and a busy disk; a verify that hangs, or has become four times
slower than expected, still fails with `final_step_timeout`. Below about
6,000 changesets the 10-minute floor decides. A store that cannot be
counted (a run against `--server`, or a count that fails) gets 20
minutes. `--final-step-timeout` overrides it all. Before the final steps
the log has the count, each step's limit and the verifies' expected time,
and a line as each step starts.

**A run stopped by a violation says so** before the final steps, with the
second it stopped at and the violation (`the run stopped early, at 41s of
120s, on a violation: [...]`), since those steps can take long; the report
has it under `stopped_early` and `summary.txt` in a `stopped` line.

`summary.txt` and `report.json` are written twice: when the swarm stops,
with `"result": "pending"` (or `fail`) and `"final_steps": "pending"`, and
again after the final steps, with `"final_steps": "done"`. A job killed
during the final steps still leaves the swarm's report; a `pending` result
means the final steps never finished. A run whose first check did not
complete never ran: its result is `incomplete` (`"final_steps": "skipped"`),
which is not a pass. While the final steps run, a line every minute names
the step and how long it has taken.

The Soak workflow fits the hosted runners' six hours: a 355-minute job,
the build bounded at 40 minutes, and a plan step that budgets five final
steps of 20 minutes plus up to 5 minutes each for the stack dumps and
`pg_stat_activity` of one that runs out, evidence 10 minutes, setup and a
margin. That leaves the swarm at most 163 minutes; a longer `duration` is
shortened to it with a warning, and one that is not of the form `2h`,
`45m`, `90s` or `1h30m` (up to four digits a unit) is refused. The
workflow does not pass `--final-step-timeout`: each step's limit follows
the changesets, and a run whose final steps outgrow the budget is cut by
the job's timeout, leaving the `pending` report and a log that names the
step it was in and that step's limit.

`summary.txt` is printed at the end and has the lines to read first:
throughput (lands per second), client land latency (p50, p95, p99, max),
the server's own view (attempts per land, CAS losses), the workload mix, the
error counters, server RSS and its slope, database and blob growth, GC
results, and the invariant counters. `report.json` has everything:

| Section | Contents |
|---|---|
| `violations`, `violation_kinds` | What broke, with the time into the run. The first one stops the run unless `--no-fail-fast` |
| `thresholds`, `baseline`, `warnings` | Each bound with its value; warnings never fail the run (408s, GC that deleted nothing, no conflicts) |
| `throughput`, `latency` | Lands per second; latency of every route, of lands per minute (a creeping p99 shows here), and land end to end including conflict redo |
| `errors`, `status_counts`, `workload` | 5xx, those attributed to restarts, transport errors, 429, 408; every counter the agents keep |
| `invariants` | How many times each check ran, and how long each phase of a round took (`ms_*`) |
| `server_metrics` | The server's Prometheus metrics merged across restarts: land outcomes and attempts, CAS losses, derive latency by kind, cache hit ratio, requests limited |
| `resources`, `samples` | RSS slope fit, CPU, database, table and blob sizes, harness RSS; the raw time series every sample interval |
| `gc`, `derive_search`, `restarts` | Each GC with its counts and whether the reachability check after it passed, each warmup, each restart |

What fails a run, and what to do:

| Kind | Meaning |
|---|---|
| `ack_lost`, `history_duplicate`, `ack_content`, `ref_vanished`, `conflict_resolved_silently` | A land the server acknowledged is missing, doubled or wrong, or a conflicted stack landed anyway. The most serious findings: keep the database, find the key (`soak <run>:<agent>:<n>` in the message) in the ref log and history |
| `blob_lost`, `blob_corrupt`, `deep_read`, `changeset_integrity`, `generation` | Something stored no longer reads back as it was written (GC, a store, or derived data) |
| `reflog`, `path_log`, `last_change`, `blame`, `search_token`, `search`, `read_integrity`, `rename_detection` | A derived answer disagrees with the history it is derived from |
| `server_error`, `transport_error`, `stall`, `deadlock`, `postgres_deadlock`, `unexpected_status`, `cli_server_error` | A 5xx, a dropped connection or a hang outside a restart, a request that gave no answer in 90 s, an agent with no progress, an answer nobody expected |
| `threshold_land_p99`, `threshold_rss_slope`, `threshold_held_growth`, `threshold_rss_ceiling`, `baseline_regression` | A bound on latency, memory growth, memory at the end or a baseline was exceeded |
| `policy`, `land_rejected`, `release` | Signing and review did not behave: an unsigned or unreviewed land was accepted, or a good one refused |
| `verify` | `leep-server verify --full --rehash` over the stores after the swarm stopped found a problem: the message names the first ones. Run it by hand on the kept data (see Verify and repair) |
| `final_check` | The final check, with the swarm stopped, ended without completing and without a violation of its own: the end state is unchecked, so the run does not pass |
| `final_step_timeout` | A final step ran past its limit (four times the expected verify for the changesets in the store, at least 10 minutes, or `--final-step-timeout`) and was killed: it hung, or became much slower. The `final steps` line of `summary.txt` has the limit, the count and what each step took. Read the `final-*` stack dumps for where it waited (for the final check, which runs in the harness, they are of the server), and `final-*-pg_stat_activity.json` for what the database was doing |

**A missing tree.** When a violation names `tree <hash>` (an answer the
harness did not expect, a gc that failed), or is a 500 while `server.log`
reports a missing tree (a 500 shows the client nothing; the newest such
line is taken, since the log lines carry no request id), the harness saves
`evidence-tree-<hash12>.json` during the run (at most three trees, written
as it goes). Before the final steps it waits up to ten minutes for the
captures, then aborts any still running, so no server of theirs is alive
while the final steps run. A capture holds the violation and the server's
version; the same request again on the same server and on servers started
fresh on the same stores (reads only: a land is not sent again); whether
the blob store has the tree's bytes and gc's records of it (its rows on
Postgres, its lines in `gc.log`); and, from the changeset of the request
back along first parents to one whose root tree is stored, whether a fresh
server's listing of each directory on the file's path names the tree.

The fresh servers run with every background worker off (`--no-migrate`,
`--indexing off`, `--warm-blame-paths 0`, `--background-repack off`,
`--background-repack-fence 3650d`, `--auto-repack off`,
`--auto-compact off`, `--search-retention off`, `--derived-segments off`),
so they do not change what the run tests. leep-soak starts one with these
flags at setup and stops if it does not start. Three writes remain, which
no flag turns off and which the run's own server makes as well: the
start's sweep of what a killed pack write left, under the store's repack
lock (the fence keeps every retired pack); an index row a read derives on
demand, written only if new; and the session task's conditional sweeps of
expired sessions, notes and events in the coordination tables. They log
to `evidence-tree-<hash12>-server-<n>.log`.

The capture's `facts` and `verdict`:

| Verdict | Needs |
|---|---|
| read outside its scope, no data lost | a fresh server reads it, and the tree is stored or the walk found a stored root it derives below (a lazily created tree is never stored, so its absence alone is no loss) |
| gc deleted live data | known not stored (the blob read answered 404), gc condemned or doomed it (a `blob-condemned-v1` or `blob-doom-v1` row: gc prints counts, never a hash, so no `gc.log` line can say it), and it is still needed: a fresh listing names it, or a fresh server fails the read too |
| data missing, not by gc as far as the run shows | known not stored, a fresh server fails the read, and gc has no row about it and no `gc.log` line naming it other than to say it could not be read (one with "not found" or "missing") |
| unclassified | anything else, including when a fresh server did not start or a read got no answer (the facts' `unknown` says which) |

A seed replays the workload plan, not the interleaving of threads and
processes, so a failure usually, but not always, reproduces. Server logs are
in `server.log` (filter `warn`: request lines are off) and each GC's output
in `gc.log`.

What it costs: the database grows by about 70 KiB per acknowledged land with
the default 100-file directories (derived rows dominate: the search index and
the path-history index rewrite a changed directory whole; `PERFORMANCE.md` has
the breakdown), blobs by about 26 KiB, and the harness itself keeps about 100 bytes per changeset and per
acknowledged land (its RSS is in the report), so an eight-hour run at full
speed needs a few hundred MiB for it. GC and each round of checks take longer as
history deepens (a GC marks from every changeset), which is why the
interval is measured from the end of one run to the start of the next.

## Code search index

`GET /v1/search/{rev}` (`leep search`, the `leep_search` MCP tool) uses the
derived kinds `blob-trigrams-v2` and `tree-trigrams-v2`, with
`blob-trigrams-keyframe-v2` and `tree-trigrams-keyframe-v2` (ADR 0014, ADR
0094, ADR 0102). They are built on demand: the first search of a tree that was never indexed derives all
of it before it can prune anything, which takes about a second per 20 000 files
(35 MiB) on in-memory stores and longer against real stores. After an import,
or before an agent swarm starts, warm a revision:

```sh
leep-server derive-search main               # uses --meta and --blobs; prints rows derived
```

It is idempotent and safe beside running servers (rows are written
idempotently; the server reads them as it goes). A later revision derives only
what changed, so run it again after large lands if you want searches to stay
fast. A search limited by `path` derives only that subtree, and a query with no
required trigram (`.*`, a pattern shorter than three bytes) derives nothing and
scans. A head's rows take about 30% of the size of the indexed text for
source code (up to about 100% for random text) plus at most 64 KiB per
directory; they live in the `derived` table, so size the metadata store for them.
A file the warmer derives after its first parent is stored as a patch on the
keyframe its previous version's row is on: tens to a few hundred bytes, and
a new keyframe (the whole set) every few dozen versions of that file (ADR
0102).
A head the warmer derives after its first parent writes, for each directory on
the changed paths, a patch on the keyframe its predecessor's row is on: a few
hundred bytes to a few KB, and a new keyframe (up to 64 KiB) every few dozen
lands of that directory. A filter with more than a quarter of its bits set is
stored as one byte and prunes nothing (ADR 0094).
Searches are bounded by the 1000-match cap and a 256 MiB scan budget per request
and by `--request-timeout`.

### Search row retention

A blob's search row is only needed while searches look at revisions that
hold the blob, and it is a pure function of the blob, so the server deletes
the rows of blobs no ref head has held for `--search-retention` (default
`14d`; `off` keeps every row) and a search that needs one again derives it
on its first probe, then stores it (ADR 0102). Revisions of the last two
weeks (open reviews, the bases agents branch from, last week's release)
search as fast as heads; an older revision pays a fetch of each blob the
query probes, once.

A pass runs every `--search-retention-interval` (default `1h`; the first 10
to 15 minutes after start) under the store-wide lease `maintenance` /
`search-retention`, so one server at a time runs it, in the index lane, so
it uses the index connections and never the land path's. It:

1. lists the refs and the ref log's moves of the window (every head a ref
   held within it, deleted refs included) and walks their trees into a set
   of live blobs (one read per distinct tree node; its cost follows the
   distinct directories the window's lands wrote, not the number of lands);
2. lists the keys of `blob-trigrams-v2` and of the retired
   `blob-trigrams-v1` (primary key only, no values), 500 at a time, and
   deletes those not live with one statement per batch, resting three times
   as long as each batch took;
3. checks the ref log before each delete and, if it moved, lists the refs
   and makes a new head's blobs live first; checks again after it, and
   derives again at once a deleted row that a head which appeared meanwhile
   holds (`leep_search_retention_rows_total{outcome="restored"}`). A restore
   that fails is tried three times and then first thing at the next pass.

Before deleting, a pass also **backfills**: it walks the current heads'
tree nodes it has not checked yet (all of them on a server's first pass,
then only what lands changed), asks which of their blobs lack a row (keys
only) and derives missing ones, about 4,096 rows a pass
(`leep_search_retention_rows_total{outcome="backfilled"}`). That repairs a
head whose directory filters are stored but whose blob rows are not: a ref
created at a commit older than the window, a revert to old content, a
rollback, or a restore lost with a restarted process. On a server that
warms the search index (`--indexing local`, or `lease` with `search`
among its `--index-kinds`; a non-zero `--warm-interval`; `--warm-search
true`) it also checks that each current
head's root directory filter is stored and derives a missing one, with its
subtree's missing filters and rows, as the warmer would
(`leep_search_retention_rows_total{kind="tree-trigrams-v2",outcome="backfilled"}`).
Every current root is asked about every pass, so filters removed since
(by a `repair drop` that finished, or by an expiry on another server) come
back even for a head checked before. A drop stopped part way can leave a
root's filter over missing descendants, which the backfill, asking only
roots, does not notice: run the drop again to the end. The nodes it
remembers as checked are forgotten once a day, so blob rows removed under stored filters are found too. The
rows its filter derivations write count against the same 4,096; past
them it leaves the rest to the next pass, and the pass still deletes. The
4,096 is a soft bound: it is asked before each write batch, and a batch
it lets through writes up to 1,024 rows, so a pass may overshoot by one
batch (keyframe rows are not counted). An unfinished backfill goes on at
about 4,096 rows a pass, one pass every `--search-retention-interval`
(hourly by default), so a head of 100,000 missing rows takes about a
day. A row or filter it cannot derive, such as one whose blob cannot be read, is
counted (`leep_search_retention_rows_total{outcome="failed"}`, by kind)
and reported in one warning a pass ("search retention's backfill could not
derive ..."), with the first error, and in the pass's log line
(`backfill_failed`); the pass still deletes, and the next pass tries
again. A `failed` count that keeps rising means a head that cannot be
indexed (a blob lost from the blob store): see `verify`. A lost lease
stops the pass, and every write the pass makes (its own rows, its filter
derivations' and its restores) asks the lease first, so a server that
lost it to a `repair drop` stops deriving.

A pass is skipped (`leep_search_retention_passes_total{outcome="skipped"}`)
when the ref log has not moved since the last pass, that pass deleted
nothing and its backfill finished, every current root's directory filter
is stored (on a server that derives them), and less than a day has
passed. Memory: a
Bloom filter over the window's blobs (10 bits a row of the kind, so about
2.5 bytes a row; a false positive, about 1%, only keeps a row) and the set
of tree nodes walked (exact, about 60 bytes a node, since skipping a node
would miss its blobs); its tree reads never fill the shared node cache.
Ref log entries are stamped by each server's clock: the window is read
`--search-retention-skew` (five minutes) past its start, so a server whose
clock runs up to that far behind does not make a head leave the window
early.

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--search-retention D\|off` | `LEEP_SEARCH_RETENTION` | `14d` | Delete the rows of blobs no ref head has held for this long; `off` keeps every row. |
| `--search-retention-interval D` | `LEEP_SEARCH_RETENTION_INTERVAL` | `1h` | How often a pass runs (the first 10 to 15 minutes after start). |
| `--search-retention-skew D` | `LEEP_SEARCH_RETENTION_SKEW` | `5m` | How far early a ref log entry may be stamped and still count, for the passes and for the `content-v1` segment seal (ADR 0106). Keep it above the real clock skew between servers, or a head can leave the window early; lower it only for tests. `--debug-search-retention-skew` is an old name for it. |

What it never deletes: a row of a blob any head held within the window,
keyframes (`blob-trigrams-keyframe-v2`, which live patches may stand on),
and directory filters. A head that takes over a whole directory from a
revision older than the window (a revert to old content, a branch from an
old commit) reuses that directory's stored filter, so the warmer derives
nothing below it; the next pass's backfill derives the rows retention
removed there, and a search before it derives what it probes.

**Space on Postgres.** A deleted row is a dead tuple until autovacuum marks
its space free; new rows then reuse it, so `derived` stops growing by the
rows retention deletes rather than shrinking. The first pass on an old store
deletes most of the kind at once: its space is reused by later lands, or
returned to the filesystem by `VACUUM FULL derived` (an exclusive lock) or
`pg_repack`. Watch `n_dead_tup` and `last_autovacuum` of `derived` in
`pg_stat_user_tables`; the defaults (ADR 0023's analyze thresholds aside)
keep up with an hourly pass. On SQLite freed pages go on the free list and
are reused; `VACUUM` returns them.

### Derived segments

`skiplist` and `history-tree-v4` hold one row per changeset that is a pure
function of history, about 1.3 KB a changeset with row overhead. Since ADR
0104 a background pass seals them into immutable **derived segments** in
the blob store (an index blob and a data blob each; changeset ids inside
are positions, so a segment takes about a tenth of the rows) named by one
`derived-segments-v1` row. Values do not change: every read asks the
database first (a row wins), then the segments. The blobs start with object
prefixes uploads cannot write, are packed and backed up like any blob, and
blob GC never condemns a live one.

Since ADR 0105 segments come in two **families**, each with its own
manifest row and store feature: `changeset-v1` (`skiplist`,
`history-tree-v4`; feature `derived-segments`) and `changeset-v2`
(`generation`, `last_merge-v1`, `root_tree`, `log-filter-v1`; feature
`derived-segments-2`). A pass runs both in turn under the one lease; what
follows applies to each family on its own (a family's backfill, retirement
and failures never stop the other). On Leep's history plus 2,000 edits the
second family takes its about 1.65 MB of rows (with Postgres overhead) down
to a segment of about 0.16 MB (docs/PERFORMANCE.md, "Derived segments, family
changeset-v2").

Since ADR 0106 a third family, `content-v1` (feature `derived-segments-3`),
holds the code search rows (`blob-trigrams-v2`, `tree-trigrams-v2`) and
their keyframes, keyed by blob and tree node. It seals a blob or directory
row only while the search row retention keeps it (below a head current now
or within the `--search-retention` of the server whose pass holds the
lease; every row with `off`), and every keyframe. **Run every server with
the same `--search-retention`**: whichever holds the lease decides what is
live. Superseded rows are not sealed: retention deletes superseded blob
rows as before, and superseded directory filters (`tree-trigrams-v2`),
which retention never deletes, stay rows as before. A sealed blob row
that becomes superseded stays in its segment until a merge leaves it out (a
segment is rewritten once a third of it is). A directory filter is never
left out, as rows never lose one: a stored filter means its whole subtree's
are, which the warmer and bounded searches rely on.
A row and its segment value are compared by the trigram set or filter they
stand for, not their bytes. Its segments hold at most 1 MiB of data, in 512 KiB blocks. On
Leep's history plus 2,000 edits the search rows' about 4.4 MB (with
Postgres overhead) become about 2.6 MB of segments (docs/PERFORMANCE.md,
"Derived segments, family content-v1").

The storage target (at most twice Git) is met with `retire` naming every
family (`--derived-segments-retire-families all`), `gc` and a `VACUUM
FULL derived` (or `VACUUM` on SQLite): that is the operator step for the
full savings. `build`, the default, keeps every row and adds the segments
(about 2.6 MB of blobs on that history). Corpus B indexes only its head;
a store whose every land the warmer indexed keeps more search rows
(patches, keyframes, superseded filters): ADR 0106 measures both.

| Flag / env | Default | What it does |
|---|---|---|
| `--derived-segments off\|build\|retire` / `LEEP_DERIVED_SEGMENTS` | `build` | `build`: seal and merge in the background, keep every row. `retire`: also delete rows a live segment holds the same value for (the one-way door below). `off`: no passes; segments already written are still read. |
| `--derived-segments-interval D` / `LEEP_DERIVED_SEGMENTS_INTERVAL` | `5m` | How often a pass runs (the first 2 to 3 minutes after start). |
| `--derived-segments-drop-failing-after D\|off` / `LEEP_DERIVED_SEGMENTS_DROP_FAILING_AFTER` | `1d` | A live segment whose blobs fail to read (an I/O error, a failing object store key; not "not stored" or damage, which are dropped at once, or after two passes once the family's feature is recorded) is kept and skipped, and dropped once it failed three passes in a row over at least this long while another segment of its family reads whole in the same pass (a real read, not an existence check). A streak restarts when the server ran no pass of the family for about two intervals. After `retire` a dropped segment's rows exist nowhere else and derive again, so keep this long enough to ride out a partial outage; `off` never drops one for that. A family none of whose live segments reads whole fails its passes and drops nothing. |
| `--derived-segments-expire-after D\|off` / `LEEP_DERIVED_SEGMENTS_EXPIRE_AFTER` | `1d` | A `content-v1` segment is rewritten without its dead values (ADR 0109) at once when they take a third of its bytes, or once they have taken at least 64 KiB and 5% of it at every pass for this long, so a store at rest reclaims what lapsed from search retention within about a day, and each segment is rewritten at most about once per this age for that rule. Also the delay after which a keyframe no stored patch names is left out, and the interval of the rounds that remove directory filters no head in the window holds, root first (by the derived segment pass, or with `--derived-segments off` by search retention, rows only). `off` leaves only the third rule: no keyframe or directory filter expires. The age clocks are kept in memory and start again when the server starts (and after a gap of over two pass intervals between its passes, as when another server held the lease): a server restarted more often than this age never expires by it, and a rolling upgrade gets a whole age before the new binary removes anything by it. Values under 5 minutes are allowed (liveness comes from the search window; this only paces) but warned about: a keyframe may then go under a derivation still writing patches on it, which derives again. |
| `--derived-segments-retire-families LIST` / `LEEP_DERIVED_SEGMENTS_RETIRE_FAMILIES` | empty (`changeset-v1`) | In `retire`, the families whose one-way door this server may pass: comma-separated names (`changeset-v2`, `content-v1`) or `all`; `changeset-v1` always. A family not named deletes rows only once its store feature is already recorded (ADR 0105). |

A pass holds the store-wide lease `maintenance` / `derived-segments`, so one
server at a time runs it, in the index lane (it uses the index connections,
never the land path's). For each family it lists the keys of the
family's kinds, and:

1. seals the rows no live segment holds once 1,024 changesets are unsealed,
   or 64 that have not grown for 10 minutes; a changeset missing a row the
   family expects (`history-tree-v4`, `log-filter-v1`: the warmer's) waits
   10 minutes for it. A
   segment holds at most 16,384 changesets and 4 MiB; a store's existing
   history is sealed in pages of that size, restartable anywhere (a
   backfill, below);
2. merges runs of four segments of one size tier (1k, 4k, 16k changesets);
   the segments merged away are collected by the next `gc` like orphans
   (`retired derived segment blobs condemned` / `deleted` in its report);
3. in mode `retire`, deletes rows whose segment has been live for 10
   minutes, after comparing each with the segment's value (an unequal row
   stays and wins, `leep_derived_segment_mismatch_total`), 1,000 a
   statement, resting as long as each step took. A `log-filter-v1` row
   may be one of several right values (a merge over the side budget stores
   a superset), so mismatches of that kind after merges are not damage.
   Rows of a segment whose blobs `gc` condemned are not deleted; the
   condemnations are read again before each delete statement, after the
   family's feature is recorded.

A pass's time and row bounds are shared by both families (the one going
first rotates), so one pass stays well under `repair`'s two-minute wait.
A merge leaves out changesets no longer stored, asked of the changesets.

**Backfill cost.** The first pass on a store with history lists every key
of both kinds once and reads every changeset's generation (in batches of
1,000, for at most a minute a pass); the passes after it seal four pages
(65,536 changesets) each without listing again, 5 s apart, and so do
retirements (65,536 rows or a minute a pass, none while a seal backfill is
under way). Each pass gives the lease up, so `repair`, which waits up to
two minutes for it, is not starved. Measured on Postgres 16 with synthetic
chains (`crates/leep-server/tests/derived_segments_backfill.rs`; one kind,
so a real store lists about twice the keys):

| Changesets | Seal passes | First pass | Each after | All passes | Retire passes, all |
|---|---|---|---|---|---|
| 500,000 | 8 | 6.2 s | 0.4 to 0.6 s | 10.1 s | 8, 45 s |
| 2,000,000 | 31 | 19.8 s | about 0.8 s | 44.7 s | 31, 106 s |

Before the listing was carried, every seal pass listed again and took 4.4
to 5.1 s at 500,000 changesets (37.4 s in all), growing with the store.
Only the first pass grows with the store (about 10 s a million changesets
of one kind here); retiring is bound by its deletes and the equal rest
after each (at most 5.7 s a pass).
`leep_derived_segment_unsealed_rows` falls as it goes.

The log line "derived segments pass (ADR 0104)" (level info) gives what a
pass did; the metrics are `leep_derived_segment_*` ([Metrics](#metrics)).
A pass that panics is logged at level error, "derived segments pass
panicked", and counted with `outcome="panic"`. Passes start again after 2
minutes, twice the GC lease's lifetime, so that whatever the panicked pass
had sent is over before the next one deletes anything; the wait doubles
for each pass that panicked since the last pass that completed, up to an
hour, so a store whose damage panics every pass is not met in a tight
loop. Lands and reads go on meanwhile.
Each server keeps the live segments' indexes in memory (about 40 bytes a
changeset) and reads a segment's data blob once (at most 4 MiB, kept under
`--derive-cache-bytes`).

**Rollout.** `build` (the default) is free to roll back: every row stays,
so a binary from before ADR 0104 reads everything and ignores the manifest
(an older `gc` may collect live segments as orphans; the next pass notices
and seals again). The storage only comes back with `retire`:

> **One-way door.** With `--derived-segments retire` the server records the
> store feature `derived-segments` before it deletes the first row. From
> then on every binary older than ADR 0104 refuses the store (see
> [Format features](#format-features)): without the rows it would derive
> whole histories again from the root (hours on a large store), and its
> `gc` would delete live segments. Going back means restoring a backup
> taken before the feature was recorded. Set `retire` only once every
> server, importer and cron job runs this release or later, on one server
> or all (passes take turns). The same holds for `derived-segments-2`
> (ADR 0105), recorded before the first `changeset-v2` row is deleted:
> from then on ADR 0104 binaries refuse the store too. **Upgrading a fleet
> that already runs `retire` does not pass it:** a family other than
> `changeset-v1` deletes rows only when named in
> `--derived-segments-retire-families` (or once its feature is recorded);
> until then it seals and merges, and the server logs once that it holds
> the family back. Name `changeset-v2` (or `all`) once every server,
> importer and cron job runs this release. Likewise `derived-segments-3`
> (ADR 0106), recorded before the first `content-v1` row (a search row or
> keyframe) is deleted: binaries of ADR 0105 and before then refuse the
> store. Name `content-v1` (or `all`) once every binary runs this release.
> An ADR 0105 `gc` refuses to run while a `content-v1` manifest row exists
> (it cannot tell that family's live segments from orphans), even in
> `build`: roll back such a fleet's `gc` only together with the servers. A store retired by an ADR 0104
> server and then run in `build` by this release records nothing new:
> rolling back from `build` stays free. No `gc` of an older binary may be
> running when a family is named: a pass skips the rows of a segment
> whose blobs a `gc` condemned (`blob-condemned-v1`), but a collect that
> started before the feature was recorded is not otherwise stopped.

Postgres and SQLite reuse the space of deleted rows for later rows, but
return it to the operating system only on `VACUUM FULL derived` (or
`pg_repack`) and `VACUUM` (docs/PERFORMANCE.md, "Derived segments").

**Repair and verify.** `verify` reads segment values like rows (so
`--full` checks them against their recomputation) and checks the manifest
(`bad_derived_manifest`) and every live segment (`bad_derived_segment`); a
segment that is not stored is a note. `repair rederive --kind skiplist`
(or `history-tree-v4`) writes a row wherever the value read, row or
segment, is missing or wrong; the row then wins. `repair drop --kind
skiplist` (or `history-tree-v4`) first stops every segment answering for
that kind (its column is cleared in the manifest), then deletes the rows,
so everything derives again. Both hold the derived-segments lease, waiting
up to two minutes for a running pass. The same holds for the kinds of
`changeset-v2` (`repair drop --kind generation` and so on clears their
columns in that family's manifest) and the search kinds of `content-v1`:
`repair drop --kind blob-trigrams-v2` (or `tree-trigrams-v2`) clears both
of its columns, keyframes with patches, and `verify` and `repair rederive`
of the search kinds visit the keys only a segment holds too. If a family's manifest does not decode,
`repair drop` replaces it with an empty one, which stops every kind of the
family answering, so it refuses unless all of the family's kinds are named (a pass seals at most four pages of
16,384 changesets and deletes at most 65,536 rows or for at most a minute,
then gives the lease up, and the next pass follows 5 s later while work is
left); `repair drop` refuses
`derived-segments-v1` itself. **Other running servers keep answering from
the segments for up to a minute** (they read the manifest again at their
next miss after 60 s): restart them, or wait a minute, before checking
that a dropped kind derives again, as for the search kinds above. Within
that minute such a server may also derive and store new rows from a stale
segment value; when a drop is meant to purge wrong values, stop or restart
the other servers before the drop, or drop again after a minute.

**Restart servers after a damaged manifest is replaced, or after a
metadata restore.** A manifest written over a damaged row takes the
writer's clock as its sequence number; if an earlier writer's clock was
ahead, running servers keep the manifest they hold (they never apply a
lower sequence) until the clocks catch up. A restored database can hold a
manifest older than the one servers hold, for the same reason. A restart
reads the manifest afresh. A pass
deletes a row only if it still holds the bytes it compared, so a row
`repair rederive` wrote is never deleted as equal to the old value.

A pass in mode `build` lists the keys of both kinds only when their
estimated count grew by 1,024 since its last listing, or 10 minutes
passed. It never replaces a manifest written by a newer `leep-server`, and
replaces a damaged one only if the store has no `derived-segments` feature
recorded. On a store with the feature it drops a segment it cannot read
only when two passes in a row agree (also on stores that cannot record
features, once this process has retired rows). A pass that cannot read a
segment's data while merging or retiring leaves it alone for the rest of
the pass, and the next pass reads it whole.

**Backups and restores.** Segments are blobs, so `backup` copies them. A
metadata snapshot can name a segment the blob copy lacks (sealed between
the two halves): after the restore, those values read as missing rows,
`verify` notes the segment, and they derive again on demand; `repair
rederive --kind skiplist --kind history-tree-v4 --missing` (and the
`changeset-v2` kinds, for a segment of that family) writes them all at
once, and the next pass drops the segment from the manifest. Segments
the snapshot does not name are orphans the next `gc` collects.
