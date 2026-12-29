//! Turning uncommitted changes into a changeset: shared by `commit`, `amend`,
//! `sync` and `stash`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use leep_core::api::REFUSED_BODY_BUDGET;
use leep_core::changeset::EXTRA_SNAPSHOT;
use leep_core::{Changeset, ChangesetId, FileChange, Hash, RepoPath};

use crate::client::{waited_for_room, Client, RoomWait, Sent, Submitted};
use crate::commands::Ctx;
use crate::error::{CliError, Delivery, ErrorKind, Result};
use crate::identity;
use crate::status::{read_content, Change, Status};

/// Unix seconds now.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The author of a new changeset: what [`identity::resolve`] finds set on
/// purpose (`--author`, `LEEP_AUTHOR`, the configs, git), else what the
/// server says for our token (its `author`, else its name), else the login
/// name. The token names who is working; the login name is only the
/// machine's account, which every agent and person sharing it would
/// otherwise commit as (`user` in many containers).
pub fn author(ctx: &Ctx, flag: Option<&str>) -> Result<String> {
    let local = identity::resolve(flag, Some(&ctx.wc))?;
    if let Some((a, s)) = &local {
        if *s != identity::Source::Login {
            return Ok(a.clone());
        }
    }
    let token = ctx
        .client
        .whoami()
        .ok()
        .and_then(|w| w.author.or(w.name))
        .filter(|a| !a.trim().is_empty());
    Ok(token
        .or(local.map(|(a, _)| a))
        .unwrap_or_else(|| "unknown".into()))
}

type Changes = BTreeMap<RepoPath, FileChange>;

/// The missing files of a small change, not sent yet.
type Held = BTreeMap<Hash, Vec<u8>>;

/// The changes `st` describes, relative to the base, with their blobs
/// uploaded. Conflicted entries are skipped: callers refuse those first.
pub fn upload_changes(ctx: &Ctx, st: &Status) -> Result<BTreeMap<RepoPath, FileChange>> {
    let (changes, _) = upload_or_hold(ctx, st, false)?;
    Ok(changes)
}

/// [`upload_changes`], but the missing files of a small change are not sent:
/// they are answered, for [`create_with`] to send with the changeset
/// (ADR 0150).
pub fn hold_small_changes(ctx: &Ctx, st: &Status) -> Result<(Changes, Held)> {
    upload_or_hold(ctx, st, true)
}

/// Store `cs` with the files [`hold_small_changes`] held back. A refusal is
/// waited out as for the uploads this replaces ([`Width::send`]).
pub fn create_with(ctx: &Ctx, cs: &Changeset, held: Held) -> Result<ChangesetId> {
    if !held.is_empty() {
        let width = Width::new(&ctx.client, 1);
        let never = AtomicBool::new(false);
        let sent = width.send(&never, 0, |client| client.submit(cs, &held, None, None))?;
        if let Some(Submitted::Stored { id, .. }) = sent {
            return Ok(id);
        }
        // Small enough to batch, which reads them from the cache; on a full
        // disk the cache may lack some, and they go one by one from here.
        let blobs: Vec<(Hash, usize)> = held.iter().map(|(h, d)| (*h, d.len())).collect();
        let cached = held.keys().all(|h| ctx.cache.has(h));
        if blobs.len() >= 2 && cached && batches_wanted(ctx) {
            upload_batched(ctx, &blobs, &Width::new(&ctx.client, upload_jobs()))?;
        } else {
            for (hash, data) in held {
                width.send(&never, data.len(), |client| {
                    client.put_blob(&hash, data.clone())
                })?;
            }
        }
    }
    ctx.client.create_changeset(cs)
}

fn upload_or_hold(ctx: &Ctx, st: &Status, hold: bool) -> Result<(Changes, Held)> {
    let mut changes = BTreeMap::new();
    // hash -> repo path, to re-read bytes for upload.
    let mut sources: BTreeMap<Hash, String> = BTreeMap::new();
    for e in &st.entries {
        let path = RepoPath::new(e.path.as_str())?;
        match (&e.now, e.change) {
            (Some(now), Change::Added | Change::Modified) => {
                sources.entry(now.content).or_insert_with(|| e.path.clone());
                changes.insert(
                    path,
                    FileChange::Modify {
                        content: now.content,
                        kind: now.kind,
                        size: now.size,
                    },
                );
            }
            (None, Change::Deleted) => {
                changes.insert(path, FileChange::Delete);
            }
            _ => {}
        }
    }

    let hashes: Vec<Hash> = sources.keys().copied().collect();
    let missing: BTreeSet<Hash> = if hashes.is_empty() {
        BTreeSet::new()
    } else {
        ctx.client.missing_blobs(hashes)?.into_iter().collect()
    };
    let hold = hold && !missing.is_empty() && {
        let mut sizes = BTreeMap::new();
        for c in changes.values() {
            if let FileChange::Modify { content, size, .. } = c {
                sizes.insert(*content, *size);
            }
        }
        let bytes = missing.iter().filter_map(|h| sizes.get(h)).sum();
        ctx.client.submits(missing.len(), bytes)
    };
    let held: Mutex<Held> = Mutex::default();
    let work: Vec<(&Hash, &String)> = sources.iter().collect();
    let jobs = upload_jobs();
    let width = Width::new(&ctx.client, jobs);
    // Small missing blobs wait here for batches (ADR 0134); the rest, and
    // all of them for a server without batches, go one PUT each below.
    let batching = missing.len() >= 2 && batches_wanted(ctx);
    let batched: Mutex<Vec<(Hash, usize)>> = Mutex::new(Vec::new());
    let uncached = AtomicUsize::new(0);
    for_each_parallel_stoppable(&work, jobs, |&(hash, path), stop| {
        let abs = ctx.wc.abs_for_read(path).ok_or_else(|| {
            CliError::user(format!(
                "{path} is below a link to a folder, outside the working copy; nothing was committed"
            ))
        })?;
        let data = read_content(&abs, &fs::symlink_metadata(&abs)?)?;
        if Hash::of_blob(&data) != *hash {
            return Err(CliError::user(format!(
                "{path} changed while committing; retry"
            )));
        }
        // The cache's copy only saves reading the file again: on a full
        // disk the blob goes from the working copy instead (ADR 0134's
        // batches read from the cache, so it goes alone).
        let cached = match ctx.cache.put(hash, &data) {
            Ok(()) => true,
            Err(e) if e.is_disk_full() => {
                uncached.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(e) => return Err(e),
        };
        if hold && missing.contains(hash) {
            held.lock().unwrap().insert(*hash, data);
        } else if missing.contains(hash) && batching && cached && data.len() <= BATCH_BLOB_MAX {
            batched.lock().unwrap().push((*hash, data.len()));
        } else if missing.contains(hash) {
            // Sent again after a refusal, each time from the copy just
            // cached, or read again from the file when there is none.
            let bytes = data.len();
            let mut first = Some(data);
            width.send(stop, bytes, |client| {
                let data = match (first.take(), cached) {
                    (Some(d), _) => d,
                    (None, true) => ctx.cache.get(hash).ok_or_else(|| {
                        CliError::user(format!("{path} left the cache while committing; retry"))
                    })?,
                    (None, false) => {
                        let again = read_content(&abs, &fs::symlink_metadata(&abs)?)?;
                        if Hash::of_blob(&again) != *hash {
                            return Err(CliError::user(format!(
                                "{path} changed while committing; retry"
                            )));
                        }
                        again
                    }
                };
                client.put_blob(hash, data)
            })?;
        }
        Ok(())
    })?;
    let uncached = uncached.into_inner();
    if uncached > 0 {
        // Not "sent": the server may have had some already.
        eprintln!(
            "warning: the disk is full, so the cache keeps no copy of {} (`leep cache prune \
             --all` frees the cache's room)",
            crate::fmt::plural(uncached, "file")
        );
    }
    let mut batched = batched.into_inner().unwrap();
    if !batched.is_empty() {
        // Sorted, so the batches do not depend on thread timing.
        batched.sort_unstable();
        upload_batched(ctx, &batched, &width)?;
    }
    Ok((changes, held.into_inner().unwrap()))
}

/// Blobs up to this size are sent in batches; a larger one goes alone.
/// Small enough that a few always share a batch.
const BATCH_BLOB_MAX: usize = 1 << 20;

/// Batches in flight at once, as for batched downloads (ADR 0111).
const BATCH_JOBS: usize = 4;

/// The largest batch body.
const BATCH_BYTES: usize = leep_core::api::MAX_BLOB_UPLOAD_BATCH_BYTES as usize;

/// How batches go, one step further down this list after each batch that
/// times out (an uplink too slow for them): batches in flight, and the
/// largest body. Past the last step every blob goes with its own `PUT`, as
/// to a server without batches, which finishes wherever single uploads of
/// small files did.
const BATCH_STEPS: [(usize, usize); 3] =
    [(BATCH_JOBS, BATCH_BYTES), (1, BATCH_BYTES), (1, 1 << 20)];

/// `LEEP_BLOB_UPLOAD_BATCH=0` sends every blob with its own PUT.
fn batch_upload_enabled() -> bool {
    std::env::var("LEEP_BLOB_UPLOAD_BATCH").map_or(true, |v| v.trim() != "0")
}

/// Whether this server takes `POST /v1/blobs/upload`. Its features came
/// with the answer to `POST /v1/blobs/missing` (ADR 0120), so this usually
/// costs no request; only when that answer did not carry them (something
/// in between dropped the header) is `GET /v1/ready` asked.
fn batches_wanted(ctx: &Ctx) -> bool {
    use leep_core::api::FEATURE_BLOB_UPLOAD_BATCH;
    if !batch_upload_enabled() {
        return false;
    }
    ctx.client
        .known_features()
        .unwrap_or_default()
        .iter()
        .any(|f| f == FEATURE_BLOB_UPLOAD_BATCH)
}

/// The version byte and the end record of a batch body.
const BATCH_FRAME: usize = 1 + 1 + 4;

/// The framed body size of a batch of `blobs`.
fn batch_bytes(blobs: &[(Hash, usize)]) -> usize {
    use leep_core::blob_batch::BLOB_OVERHEAD;
    BATCH_FRAME
        + blobs
            .iter()
            .map(|(_, size)| BLOB_OVERHEAD + size)
            .sum::<usize>()
}

/// The batches of `blobs` (hash and size): runs of at most
/// [`leep_core::api::MAX_BLOB_UPLOAD_BATCH`] blobs whose framed body stays
/// within `cap` bytes (a lone larger blob is a batch of its own).
fn plan_batches(blobs: &[(Hash, usize)], cap: usize) -> Vec<&[(Hash, usize)]> {
    use leep_core::api::MAX_BLOB_UPLOAD_BATCH;
    use leep_core::blob_batch::BLOB_OVERHEAD;
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, BATCH_FRAME);
    for (i, (_, size)) in blobs.iter().enumerate() {
        let add = BLOB_OVERHEAD + size;
        if i > start && (i - start == MAX_BLOB_UPLOAD_BATCH || bytes + add > cap) {
            out.push(&blobs[start..i]);
            (start, bytes) = (i, BATCH_FRAME);
        }
        bytes += add;
    }
    if start < blobs.len() {
        out.push(&blobs[start..]);
    }
    out
}

/// The time one attempt at a batch of `bytes` may take: the per-blob
/// download rule this was modelled on, 30 s plus the body at
/// 32 KiB/s, capped at the client's 300 s. A resend after a dropped
/// connection or a 503 (`Client::put_blob_batch`) gets it again, so a
/// batch as a whole can take longer. A full 8 MiB batch gets 286 s, so with
/// [`BATCH_JOBS`] in flight an uplink under about 4 x 8 MiB / 286 s, about
/// 115 KiB/s, times batches out; the upload then steps down
/// ([`BATCH_STEPS`]) instead of failing. `LEEP_UPLOAD_BATCH_TIMEOUT_SCALE`
/// divides it, for tests of slow links only.
pub(crate) fn batch_timeout(bytes: usize) -> Duration {
    let scale = std::env::var("LEEP_UPLOAD_BATCH_TIMEOUT_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1);
    Duration::from_secs(30)
        .saturating_add(Duration::from_secs(bytes as u64 / (32 * 1024)))
        .min(Duration::from_secs(300))
        / scale
}

/// Where an upload is in [`BATCH_STEPS`]; `BATCH_STEPS.len()` is single
/// `PUT`s.
#[derive(Default)]
struct Pace(Mutex<usize>);

impl Pace {
    fn now(&self) -> usize {
        *self.0.lock().unwrap()
    }

    /// A batch of `bytes` sent at step `sent` timed out: go down from that
    /// step, skipping steps that would send the same batch the same way,
    /// and say so once per step. Only a batch sent at the current step
    /// moves it: the others in flight then timed out on the same link.
    fn timed_out(&self, sent: usize, bytes: usize, width: &Width) {
        let mut now = self.0.lock().unwrap();
        if *now != sent {
            return;
        }
        *now = next_step(sent, bytes);
        width.limit(BATCH_STEPS.get(*now).map_or(1, |s| s.0));
        let what = match BATCH_STEPS.get(*now) {
            None => "sending the rest one at a time",
            Some((1, cap)) if *cap == BATCH_BYTES => "sending one batch at a time",
            Some(_) => "sending smaller batches",
        };
        eprintln!("leep: a batch of blobs timed out (a slow link?); {what}");
    }

    fn single(&self) {
        *self.0.lock().unwrap() = BATCH_STEPS.len();
    }
}

/// The step after `sent` for a batch of `bytes` that timed out there.
fn next_step(sent: usize, bytes: usize) -> usize {
    let jobs = BATCH_STEPS[sent].0;
    let mut next = sent + 1;
    while BATCH_STEPS
        .get(next)
        .is_some_and(|&(j, cap)| j == jobs && cap >= bytes)
    {
        next += 1;
    }
    next
}

/// Send `blobs` (already in the cache) in batches, at first
/// [`BATCH_JOBS`] at once, a refusal narrowing how many go as for single
/// uploads. A batch that times out is sent again a step down
/// ([`BATCH_STEPS`]): fewer in flight, then smaller, then one `PUT` per
/// blob through `puts`; batches are idempotent, so sending one again is
/// safe. When the server or a proxy refuses the path or the size
/// ([`crate::client::BatchPut::Refused`]), say so once and send that
/// batch's blobs, and every later batch's, one `PUT` at a time; the
/// refused batch is not sent again.
fn upload_batched(ctx: &Ctx, blobs: &[(Hash, usize)], puts: &Width) -> Result<()> {
    use crate::client::BatchPut;
    let batches = plan_batches(blobs, BATCH_STEPS[0].1);
    let width = Width::new(&ctx.client, BATCH_STEPS[0].0);
    let pace = Pace::default();
    let told = std::sync::Once::new();
    let read = |h: &Hash| {
        ctx.cache.get(h).ok_or_else(|| {
            CliError::user(format!("blob {h} left the cache while committing; retry"))
        })
    };
    // Once a batch has failed for good, the others stop at their next
    // request: the commit fails anyway, and up to 1,024 single PUTs each
    // would only hold the error back. A stopped worker returns Ok, so the
    // error reported is the failed batch's.
    let one_by_one = |batch: &[(Hash, usize)], stop: &AtomicBool| -> Result<()> {
        for (h, size) in batch {
            if puts
                .send(stop, *size, |client| client.put_blob(h, read(h)?))?
                .is_none()
            {
                break;
            }
        }
        Ok(())
    };
    for_each_parallel_stoppable(&batches, BATCH_JOBS, |batch, stop| {
        let mut todo: Vec<&[(Hash, usize)]> = vec![batch];
        while let Some(part) = todo.pop() {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let step = pace.now();
            let Some(&(_, cap)) = BATCH_STEPS.get(step) else {
                one_by_one(part, stop)?;
                continue;
            };
            let bytes = batch_bytes(part);
            if part.len() > 1 && bytes > cap {
                todo.extend(plan_batches(part, cap).into_iter().rev());
                continue;
            }
            let mut body = leep_core::blob_batch::Encoder::new();
            for (h, _) in part {
                body.blob(h, &read(h)?);
            }
            let body = body.finish();
            let timeout = batch_timeout(body.len());
            let send = |client: &Client| client.put_blob_batch(body.clone(), timeout);
            match width.send(stop, body.len(), send) {
                Ok(None) => return Ok(()),
                Ok(Some(BatchPut::Stored(n))) if n as usize == part.len() => {}
                Ok(Some(BatchPut::Stored(n))) => {
                    return Err(CliError::server(format!(
                        "the server stored {n} of the {} blobs of a batch; retry",
                        part.len()
                    )));
                }
                Ok(Some(BatchPut::Refused(status))) => {
                    pace.single();
                    told.call_once(|| {
                        eprintln!(
                            "leep: the server or a proxy refused a batch of blobs (HTTP {status}); \
                             sending the rest one at a time"
                        );
                    });
                    one_by_one(part, stop)?;
                }
                Err(e) if e.kind() == ErrorKind::Timeout => {
                    pace.timed_out(step, bytes, &width);
                    todo.push(part);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })
}

/// Blob uploads in flight at once, unless `LEEP_UPLOAD_JOBS` says otherwise.
/// Each upload is one small request, so a sequential commit of many files
/// waits on round trips, not bandwidth. 32, as for downloads (see
/// "Checkout from a remote sandbox" in docs/PERFORMANCE.md): a server that
/// caps a token's requests in flight lower gets [`Width`] narrowing instead.
const UPLOAD_JOBS: usize = 32;

/// Tries per blob while the server refuses uploads for being over the
/// token's limits (429).
const LIMITED_TRIES: u32 = 8;
/// Pause after a 429 that states none, and the longest one waited: a longer
/// `Retry-After` is a rate limit the caller should hear about.
const LIMITED_PAUSE: Duration = Duration::from_secs(1);
const MAX_LIMITED_PAUSE: Duration = Duration::from_secs(10);

/// Times in a row an upload may be lost with its connection where refusals
/// were seen, each of them after `Client::send`'s own resends. Few, since
/// the connection may fail for a reason of its own, such as a proxy that
/// cuts long uploads, and each time costs the whole upload.
const LOST_TRIES: u32 = 3;

/// How many uploads may be in flight now. The server does not say how many
/// requests a token may have in flight (`--max-concurrent-per-token`), nor
/// how many uploads of these sizes its body budget holds, so a 429, or a
/// refusal for that budget, halves the width, and the blob is sent again
/// after the pause: a capped server costs a few refusals, not the commit.
/// Only a refusal of an upload sent at the current width narrows it: the
/// rest of a burst says nothing new, and narrowing on each (or to what was in
/// flight when each went, which the server sees in another order) took it
/// down to one.
struct Width {
    client: Client,
    now: Mutex<WidthNow>,
    freed: Condvar,
    /// The body budget refused one of its uploads.
    refused: AtomicBool,
}

struct WidthNow {
    allowed: usize,
    in_flight: usize,
    /// Bumped by each narrowing.
    round: u64,
}

impl Width {
    fn new(client: &Client, jobs: usize) -> Width {
        Width {
            client: client.returning_refused_uploads(),
            now: Mutex::new(WidthNow {
                allowed: jobs.max(1),
                in_flight: 0,
                round: 0,
            }),
            freed: Condvar::new(),
            refused: AtomicBool::new(false),
        }
    }

    /// Send one upload, again after each refusal. It gives up its place
    /// before the pause, so what the budget holds goes on. A refusal for the
    /// body budget is waited out as every other request's
    /// ([`Client::wait_refused`]), counting its tries and pauses and not the
    /// time in line here: a commit of large files on a slow line can take
    /// longer than that. `bytes` is the size of its body. The server refuses
    /// without reading the body, so a refusal can be lost with its
    /// connection: once one was seen, a lost upload gives up its place and
    /// goes again too, up to [`LOST_TRIES`] times in a row.
    /// `None` once `stop` is set: the call has failed already, for a reason
    /// that this upload's must not hide.
    fn send<T>(
        &self,
        stop: &AtomicBool,
        bytes: usize,
        mut f: impl FnMut(&Client) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut tries = 0;
        let mut room = RoomWait::default();
        let mut lost_in_a_row = 0;
        loop {
            let mut slot = {
                let mut now = self.now.lock().unwrap();
                while now.in_flight >= now.allowed {
                    now = self.freed.wait(now).unwrap();
                }
                now.in_flight += 1;
                Slot {
                    width: self,
                    round: now.round,
                    limited: false,
                }
            };
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let started = Instant::now();
            let r = f(&self.client);
            let sent = Sent {
                bytes: bytes as u64,
                took: started.elapsed(),
            };
            let no_room = matches!(&r, Err(e) if e.refused() == Some(REFUSED_BODY_BUDGET));
            if no_room {
                self.refused.store(true, Ordering::Relaxed);
            }
            let lost = self.refused.load(Ordering::Relaxed)
                && matches!(&r, Err(e) if e.kind() == ErrorKind::Unreachable
                    && e.delivery() == Delivery::Unknown);
            let limited = matches!(&r, Err(e) if e.kind() == ErrorKind::RateLimited);
            let again = limited || no_room || lost;
            slot.limited = again;
            drop(slot);
            let e = match r {
                Ok(done) => return Ok(Some(done)),
                Err(_) if again && stop.load(Ordering::Relaxed) => return Ok(None),
                Err(e) => e,
            };
            let pause = e
                .retry_after_ms()
                .map_or(LIMITED_PAUSE, Duration::from_millis);
            if lost {
                lost_in_a_row += 1;
                if lost_in_a_row >= LOST_TRIES {
                    return Err(e);
                }
                std::thread::sleep(crate::client::jittered(pause));
                continue;
            }
            lost_in_a_row = 0;
            if no_room {
                let stated = e.retry_after_ms().map(Duration::from_millis);
                if self.client.wait_refused(stated, sent, &mut room) {
                    continue;
                }
                return Err(waited_for_room(e, room));
            }
            tries += 1;
            if !limited || tries >= LIMITED_TRIES || pause > MAX_LIMITED_PAUSE {
                return Err(e);
            }
            // Refused in one burst, so not back in one.
            std::thread::sleep(crate::client::jittered(pause));
        }
    }

    /// At most `jobs` in flight from now on.
    fn limit(&self, jobs: usize) {
        let mut now = self.now.lock().unwrap();
        now.allowed = now.allowed.min(jobs.max(1));
        now.round += 1;
    }

    #[cfg(test)]
    fn allowed(&self) -> usize {
        self.now.lock().unwrap().allowed
    }
}

/// One upload's place in a [`Width`], given back when dropped, also when
/// the upload panics, so the uploads waiting for it do not wait forever.
struct Slot<'a> {
    width: &'a Width,
    round: u64,
    limited: bool,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut now = self
            .width
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        now.in_flight -= 1;
        if self.limited && self.round == now.round {
            now.allowed = (now.allowed / 2).max(1);
            now.round += 1;
        }
        drop(now);
        self.width.freed.notify_all();
    }
}

fn upload_jobs() -> usize {
    jobs_from_env("LEEP_UPLOAD_JOBS", UPLOAD_JOBS)
}

/// A worker count from the variable `var`: a positive integer, capped at
/// 256; unset, empty or unparsable means `default`.
pub(crate) fn jobs_from_env(var: &str, default: usize) -> usize {
    parse_jobs(std::env::var(var).ok().as_deref(), default)
}

fn parse_jobs(v: Option<&str>, default: usize) -> usize {
    v.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .map_or(default, |n| n.min(256))
}

/// Run `f` on every item with at most `jobs` threads, each holding one
/// item's bytes at a time. After a failure no new item starts. Items are
/// taken in order, so every item before a failing one has run, and the
/// error returned is the earliest item's: the one a sequential loop would
/// have reported.
pub(crate) fn for_each_parallel<T: Sync>(
    items: &[T],
    jobs: usize,
    f: impl Fn(&T) -> Result<()> + Sync,
) -> Result<()> {
    for_each_parallel_stoppable(items, jobs, |item, _| f(item))
}

/// [`for_each_parallel`], also handing `f` the flag that is set once an
/// item has failed, so a long-running `f` (one that waits to try again)
/// can give up early instead of holding up the failed call.
pub(crate) fn for_each_parallel_stoppable<T: Sync>(
    items: &[T],
    jobs: usize,
    f: impl Fn(&T, &AtomicBool) -> Result<()> + Sync,
) -> Result<()> {
    let jobs = jobs.clamp(1, items.len().max(1));
    if jobs == 1 {
        let never = AtomicBool::new(false);
        return items.iter().try_for_each(|item| f(item, &never));
    }
    let (tx, rx) = mpsc::channel();
    for item in items.iter().enumerate() {
        tx.send(item).expect("receiver is alive");
    }
    drop(tx);
    let queue = Mutex::new(rx);
    let stop = AtomicBool::new(false);
    let first: Mutex<Option<(usize, CliError)>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok((i, item)) = queue.lock().unwrap().recv() else {
                    break;
                };
                if let Err(e) = f(item, &stop) {
                    stop.store(true, Ordering::Relaxed);
                    let mut first = first.lock().unwrap();
                    if first.as_ref().is_none_or(|(j, _)| i < *j) {
                        *first = Some((i, e));
                    }
                }
            });
        }
    });
    match first.into_inner().unwrap() {
        Some((_, e)) => Err(e),
        None => Ok(()),
    }
}

/// Store the working copy's uncommitted changes as a changeset on top of the
/// base, marked `leep.snapshot = kind`. No ref points at it and the working
/// copy is not touched.
pub fn create(ctx: &Ctx, st: &Status, message: String, kind: &str) -> Result<ChangesetId> {
    let changes = upload_changes(ctx, st)?;
    let cs = Changeset {
        parents: ctx.wc.state.base.into_iter().collect(),
        author: author(ctx, None)?,
        timestamp: now_secs(),
        message,
        changes,
        extra: BTreeMap::from([(EXTRA_SNAPSHOT.to_string(), kind.to_string())]),
    };
    ctx.client.create_changeset(&cs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn sized(sizes: &[usize]) -> Vec<(Hash, usize)> {
        sizes
            .iter()
            .enumerate()
            .map(|(i, s)| (Hash::of_blob(&i.to_le_bytes()), *s))
            .collect()
    }

    /// Batches stay within the record cap and the byte cap, framing
    /// included, keep every blob once and in order.
    #[test]
    fn batches_stay_within_both_caps() {
        use leep_core::api::{MAX_BLOB_UPLOAD_BATCH, MAX_BLOB_UPLOAD_BATCH_BYTES};
        use leep_core::blob_batch::BLOB_OVERHEAD;
        let framed =
            |b: &[(Hash, usize)]| 6 + b.iter().map(|(_, s)| BLOB_OVERHEAD + s).sum::<usize>();
        let cap = MAX_BLOB_UPLOAD_BATCH_BYTES as usize;
        let cases = [
            sized(&[]),
            sized(&[10; 3000]),
            sized(&[BATCH_BLOB_MAX; 20]),
            // Exactly at the byte cap with its framing, then one byte over.
            sized(&[cap - 6 - BLOB_OVERHEAD]),
            sized(&[cap - 6 - 2 * BLOB_OVERHEAD - 1, 1, 0]),
        ];
        for blobs in &cases {
            let batches = plan_batches(blobs, BATCH_BYTES);
            let flat: Vec<_> = batches.iter().flat_map(|b| b.iter()).collect();
            assert_eq!(flat, blobs.iter().collect::<Vec<_>>());
            for b in &batches {
                assert!(!b.is_empty());
                assert!(b.len() <= MAX_BLOB_UPLOAD_BATCH);
                assert!(framed(b) <= cap, "{} bytes", framed(b));
            }
        }
        assert_eq!(plan_batches(&cases[1], BATCH_BYTES).len(), 3);
        assert_eq!(plan_batches(&cases[3], BATCH_BYTES).len(), 1);
        assert_eq!(
            plan_batches(&cases[4], BATCH_BYTES)
                .iter()
                .map(|b| b.len())
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }

    /// A batch that times out goes down a step: from four in flight to
    /// one, then to smaller bodies, then to single PUTs, skipping a step
    /// that would send the same batch the same way.
    #[test]
    fn a_timed_out_batch_steps_down() {
        let mib = 1 << 20;
        assert_eq!(next_step(0, 8 * mib), 1);
        assert_eq!(next_step(0, 100), 1, "fewer in flight helps any size");
        assert_eq!(next_step(1, 8 * mib), 2);
        assert_eq!(
            next_step(1, mib),
            3,
            "a body under 1 MiB gains nothing at step 2"
        );
        assert_eq!(next_step(2, mib), 3);
        assert_eq!(BATCH_STEPS.len(), 3);
    }

    /// Only a batch sent at the current step moves it, so a burst of
    /// timeouts on one link is one step, and the width follows the step.
    #[test]
    fn a_burst_of_timeouts_is_one_step() {
        let pace = Pace::default();
        let width = Width::new(&idle(), BATCH_JOBS);
        for _ in 0..BATCH_JOBS {
            pace.timed_out(0, 1 << 20, &width);
        }
        assert_eq!((pace.now(), width.allowed()), (1, 1));
        pace.timed_out(1, 2 << 20, &width);
        assert_eq!(pace.now(), 2);
        pace.timed_out(1, 2 << 20, &width);
        assert_eq!(pace.now(), 2, "sent before the last step");
        pace.timed_out(2, 1 << 20, &width);
        assert_eq!(pace.now(), BATCH_STEPS.len());
    }

    /// 30 s plus the body at 32 KiB/s, at most 300 s: a full batch has
    /// 286 s, so four in flight finish on an uplink of about 115 KiB/s;
    /// below that the upload steps down.
    #[test]
    fn a_batch_has_time_for_its_size() {
        assert_eq!(batch_timeout(0), Duration::from_secs(30));
        assert_eq!(batch_timeout(32 * 1024), Duration::from_secs(31));
        let full = leep_core::api::MAX_BLOB_UPLOAD_BATCH_BYTES as usize;
        assert_eq!(batch_timeout(full), Duration::from_secs(286));
        assert_eq!(batch_timeout(usize::MAX), Duration::from_secs(300));
        let slowest = (BATCH_JOBS * full) as f64 / 286.0 / 1024.0;
        assert!((114.0..115.0).contains(&slowest), "{slowest}");
    }

    #[test]
    fn job_counts_parse_with_a_default_and_a_cap() {
        assert_eq!(parse_jobs(None, 8), 8);
        assert_eq!(parse_jobs(Some(""), 8), 8);
        assert_eq!(parse_jobs(Some("0"), 8), 8);
        assert_eq!(parse_jobs(Some("lots"), 16), 16);
        assert_eq!(parse_jobs(Some(" 4 "), 16), 4);
        assert_eq!(parse_jobs(Some("100000"), 16), 256);
    }

    /// Uploads go 32 at a time, as downloads do, unless the environment
    /// says otherwise.
    #[test]
    fn uploads_default_to_as_many_jobs_as_downloads() {
        assert_eq!(parse_jobs(None, UPLOAD_JOBS), 32);
        assert_eq!(
            UPLOAD_JOBS,
            crate::materialize::DOWNLOAD_JOBS,
            "uploads and downloads meet the same per-token cap"
        );
    }

    static NEVER: AtomicBool = AtomicBool::new(false);

    /// A client no request goes through: it only waits.
    fn idle() -> Client {
        Client::new("http://127.0.0.1:1")
    }

    fn limited(ms: u64) -> CliError {
        CliError::new(ErrorKind::RateLimited, "too many concurrent requests")
            .with_retry_after_ms(ms)
    }

    /// A 429 halves the width and sends the blob again; another error, a
    /// long stated pause or too many refusals end it.
    #[test]
    fn a_refused_upload_narrows_the_width_and_is_sent_again() {
        let width = Width::new(&idle(), 32);
        let calls = AtomicUsize::new(0);
        let e = width
            .send(&NEVER, 0, |_| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(CliError::server("boom"))
            })
            .unwrap_err();
        assert_eq!(
            (e.kind(), calls.load(Ordering::SeqCst)),
            (ErrorKind::Server, 1)
        );
        assert_eq!(width.allowed(), 32, "only a 429 narrows it");

        let calls = AtomicUsize::new(0);
        let e = width
            .send(&NEVER, 0, |_| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(limited(60_000))
            })
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::RateLimited);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a minute's pause is reported"
        );
        assert_eq!(width.allowed(), 16);

        let calls = AtomicUsize::new(0);
        let r = width.send(&NEVER, 0, |_| match calls.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => Err(limited(0)),
            _ => Ok(7),
        });
        assert_eq!(r.unwrap(), Some(7));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(width.allowed(), 4);

        let calls = AtomicUsize::new(0);
        width
            .send(&NEVER, 0, |_| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(limited(0))
            })
            .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), LIMITED_TRIES as usize);
        assert_eq!(width.allowed(), 1, "never below one");
    }

    /// A burst of refusals against a cap halves the width once per round,
    /// so it settles at the cap's half or above, not at one.
    #[test]
    fn a_burst_of_refusals_settles_near_the_cap() {
        const CAP: usize = 8;
        let width = Width::new(&idle(), 32);
        let now = AtomicUsize::new(0);
        let items: Vec<usize> = (0..400).collect();
        for_each_parallel(&items, 32, |_| {
            width
                .send(&NEVER, 0, |_| {
                    let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                    std::thread::sleep(Duration::from_millis(1));
                    now.fetch_sub(1, Ordering::SeqCst);
                    if n > CAP {
                        return Err(limited(0));
                    }
                    Ok(())
                })
                .map(|_| ())
        })
        .unwrap();
        let allowed = width.allowed();
        assert!((CAP / 2..=CAP).contains(&allowed), "{allowed}");
    }

    fn no_room() -> CliError {
        CliError::server("server busy")
            .with_refused(Some(REFUSED_BODY_BUDGET.into()))
            .with_retry_after_ms(0)
    }

    /// A budget that holds two of a commit's uploads at a time: the width
    /// comes down, an upload that waits holds no place, and every one arrives,
    /// though most are refused more often than a 429 of another limit may. The
    /// token's share of the budget refuses like the whole.
    #[test]
    fn uploads_larger_than_the_body_budget_together_all_arrive() {
        const FIT: usize = 2;
        let width = Width::new(&idle(), 32);
        let (now, stored) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..40).collect();
        for_each_parallel(&items, 32, |_| {
            width
                .send(&NEVER, 0, |_| {
                    let n = now.fetch_add(1, Ordering::SeqCst);
                    let fits = n < FIT;
                    if fits {
                        std::thread::sleep(Duration::from_millis(20));
                        stored.fetch_add(1, Ordering::SeqCst);
                    }
                    now.fetch_sub(1, Ordering::SeqCst);
                    if fits {
                        Ok(())
                    } else if n % 2 == 0 {
                        Err(no_room())
                    } else {
                        Err(limited(0).with_refused(Some(REFUSED_BODY_BUDGET.into())))
                    }
                })
                .map(|_| ())
        })
        .unwrap();
        assert_eq!(stored.load(Ordering::SeqCst), items.len());
        assert!((1..=FIT).contains(&width.allowed()), "{}", width.allowed());
    }

    /// The wait for room ends, though the budget never frees.
    #[test]
    fn a_wait_for_room_is_bounded() {
        let calls = AtomicUsize::new(0);
        let client = idle().with_admission_wait(Duration::from_millis(400));
        let e = Width::new(&client, 4)
            .send(&NEVER, 0, |_| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(no_room())
            })
            .unwrap_err();
        assert_eq!(e.refused(), Some(REFUSED_BODY_BUDGET));
        assert!(e.hint().unwrap().contains("did nothing with it"));
        assert!((2..=5).contains(&calls.load(Ordering::SeqCst)));
    }

    /// An upload lost with its connection goes again a few times, but only
    /// after the server was seen to refuse one, and only if it may have gone
    /// out.
    #[test]
    fn a_lost_upload_goes_again_once_the_budget_has_refused_one() {
        fn lost(d: Delivery) -> CliError {
            CliError::new(ErrorKind::Unreachable, "cannot reach")
                .with_delivery(d)
                .with_retry_after_ms(0)
        }
        // The answers in order, then it is stored: how it ended, the uploads
        // sent, and the width after.
        let send = |width: &Width, answers: &[&dyn Fn() -> CliError]| {
            let mut calls = 0;
            let sent = width.send(&NEVER, 0, |_| {
                calls += 1;
                answers.get(calls - 1).map_or(Ok(()), |e| Err(e()))
            });
            (sent.map_err(|e| e.kind()).err(), calls, width.allowed())
        };
        let gone = || lost(Delivery::Unknown);
        let unsent = || lost(Delivery::NotSent);
        let failed = Some(ErrorKind::Unreachable);
        let width = Width::new(&idle(), 32);
        assert_eq!(send(&width, &[&gone]), (failed, 1, 32));
        assert_eq!(send(&width, &[&no_room, &gone]), (None, 3, 8));
        // Not without end: the connection may fail for a reason of its own.
        assert_eq!(
            send(&width, &[&gone, &no_room, &gone, &gone, &gone]),
            (failed, 5, 1)
        );
        assert_eq!(send(&width, &[&unsent]), (failed, 1, 1));
    }

    /// While the first file waits for room a later one fails for good: the
    /// call fails with that, not with the first one's refusal, and the first
    /// is not sent again.
    #[test]
    fn a_wait_for_room_does_not_hide_what_failed() {
        let width = Width::new(&idle(), 2);
        let (refused, late) = (AtomicBool::new(false), AtomicBool::new(false));
        let e = for_each_parallel_stoppable(&[0, 1], 2, |item, stop| {
            if *item == 0 {
                width.send(stop, 0, |_| -> Result<()> {
                    late.fetch_or(stop.load(Ordering::SeqCst), Ordering::SeqCst);
                    refused.store(true, Ordering::SeqCst);
                    Err(no_room())
                })?;
                return Ok(());
            }
            while !refused.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            width.send(stop, 0, |_| -> Result<()> {
                Err(CliError::user("no such file"))
            })?;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(e.message(), "no such file");
        assert!(!late.load(Ordering::SeqCst));
    }

    /// An upload that panics gives its place back: the next one does not
    /// wait for it forever.
    #[test]
    fn a_panicking_upload_frees_its_place() {
        let width = Width::new(&idle(), 1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            width.send(&NEVER, 0, |_| -> Result<()> { panic!("upload panicked") })
        }));
        assert!(panicked.is_err());
        assert_eq!(width.send(&NEVER, 0, |_| Ok(1)).unwrap(), Some(1));
    }

    /// No more than the width is in flight at once.
    #[test]
    fn uploads_in_flight_stay_within_the_width() {
        let width = Width::new(&idle(), 3);
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..100).collect();
        for_each_parallel(&items, 8, |_| {
            width
                .send(&NEVER, 0, |_| {
                    peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(1));
                    now.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .map(|_| ())
        })
        .unwrap();
        assert!((1..=3).contains(&peak.load(Ordering::SeqCst)), "{peak:?}");
    }

    #[test]
    fn every_item_runs_once_whatever_the_job_count() {
        for jobs in [0, 1, 3, 8, 500] {
            let seen: Vec<AtomicUsize> = (0..100).map(|_| AtomicUsize::new(0)).collect();
            let items: Vec<usize> = (0..100).collect();
            for_each_parallel(&items, jobs, |&i| {
                seen[i].fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            assert!(seen.iter().all(|n| n.load(Ordering::SeqCst) == 1), "{jobs}");
        }
        for_each_parallel(&[] as &[u8], 8, |_| unreachable!()).unwrap();
    }

    #[test]
    fn the_earliest_failure_wins_and_later_items_do_not_start() {
        let items: Vec<usize> = (0..1000).collect();
        let ran = AtomicUsize::new(0);
        let e = for_each_parallel(&items, 8, |&i| {
            ran.fetch_add(1, Ordering::SeqCst);
            if i == 10 {
                // A later item fails first; the earlier one still wins.
                std::thread::sleep(std::time::Duration::from_millis(50));
            } else {
                // Not instant, or the other threads could finish all 1,000
                // before item 11's thread is scheduled to set the stop flag.
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
            if [10, 11, 500].contains(&i) {
                return Err(CliError::user(format!("item {i}")));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(e.to_string(), "item 10");
        assert!(ran.load(Ordering::SeqCst) < 1000, "stopped early");
    }

    #[test]
    fn a_running_item_sees_the_stop_flag_once_another_fails() {
        let items: Vec<usize> = (0..2).collect();
        let saw_stop = AtomicBool::new(false);
        let e = for_each_parallel_stoppable(&items, 2, |&i, stop| {
            if i == 1 {
                return Err(CliError::user("item 1"));
            }
            // Item 0 waits for the flag as a retrying download would.
            let start = std::time::Instant::now();
            while !stop.load(Ordering::Relaxed) {
                assert!(start.elapsed().as_secs() < 10, "the flag was never set");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            saw_stop.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(e.to_string(), "item 1");
        assert!(saw_stop.load(Ordering::SeqCst));
    }
}
