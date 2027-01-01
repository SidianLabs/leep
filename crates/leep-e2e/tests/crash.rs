//! Crash consistency with the real binaries (ADR 0021): `leep-server` is
//! killed with SIGKILL at seeded random moments while agents commit and land,
//! `leep-server gc` is killed mid-collect, and after every kill the stores
//! are checked from outside: every ref reaches only readable data, every land
//! a client was told succeeded is in history, the ref log replays to the refs,
//! and garbage collection never removed anything reachable.
//!
//! Knobs: `LEEP_CRASH_ROUNDS` (kills per backend, default 3), `LEEP_CRASH_SEED`
//! (default fixed), `LEEP_CRASH_AGENTS` (HTTP agents, default 6). The kill
//! schedule and the workload derive from the seed, which every failure
//! prints; thread scheduling stays up to the OS, so a seed replays the plan,
//! not the interleaving. `LEEP_CRASH_REAL_LEASE=1` waits out the 60 s
//! lease each killed gc or server leaves instead of marking it expired (see
//! `lapse_leases_of`); the nightly soak sets it. Run `cargo build
//! --workspace` first.

mod common;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::*;
use leep_core::api::{
    CreateChangesetResponse, LandRequest, LandResponse, RefResponse, SubmitResponse,
};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, LandId, RepoPath};
use leep_derive::Repo;
use leep_testkit::Rng;

const DEFAULT_SEED: u64 = 0x1EE9_C4A5;
const CLI_AGENTS: usize = 2;
/// Server request timeout, and a fence comfortably above it (ADR 0012).
const REQUEST_TIMEOUT: &str = "2s";
const LIVE_FENCE: &str = "4s";
/// Orphans planted for the killed-collect round: enough that a collect takes
/// well over the kill delay (each delete is several committed statements).
const PLANTED: usize = 400;

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One file a client commits, and the message that identifies it in history.
#[derive(Clone)]
struct Step {
    path: String,
    body: String,
    msg: String,
}

/// A land a client was told succeeded.
struct Confirmed {
    steps: Vec<Step>,
    landed: ChangesetId,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Agents start no new work while set: the main thread waits out a
    /// killed GC's lease without the history growing meanwhile.
    pause: AtomicBool,
    confirmed: Mutex<Vec<Confirmed>>,
    /// Changesets whose trees a store check has read.
    trees_read: Mutex<HashSet<ChangesetId>>,
    /// Answers that were neither a success nor a plain "try again".
    odd: Mutex<Vec<String>>,
    retries: Mutex<u64>,
    /// Lands the server did not admit because the queue was full (ADR
    /// 0060), each sent again.
    not_admitted: Mutex<u64>,
}

impl Shared {
    /// Wait while the main thread has paused new work.
    fn hold(&self) {
        while self.pause.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn note_retry(&self, why: &str) {
        *self.retries.lock().unwrap() += 1;
        // 503 with `Leep-Refused: admission`: nothing was done, so the
        // land is sent again, with or without a land id.
        if why.contains("land not admitted") {
            *self.not_admitted.lock().unwrap() += 1;
            return;
        }
        // 408 (request timeout), 409 (GC in flight) and connection failures
        // are the expected ways a retry arises; anything else is recorded.
        let expected = [
            "connect",
            "reset",
            "refused",
            "broken",
            "cut short",
            "truncated",
            "cannot reach",
            "stopped answering",
            "was lost before its answer came",
            "cut off after",
            "error sending request",
        ]
        .iter()
        .any(|w| why.contains(w))
            || why.starts_with("408")
            || why.contains("408 Request Timeout")
            || why.starts_with("409")
            || why.contains("missing blob");
        if !expected {
            self.odd.lock().unwrap().push(why.to_string());
        }
    }
}

/// Raises the agents' stop flag when dropped, panics included.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// `eprintln!` that libtest does not capture: these tests run for minutes,
/// and a run the watchdog ends never prints what was captured.
macro_rules! progress {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

/// Ends the test binary once a crash test runs past its budget
/// (`LEEP_CRASH_BUDGET_SECS`, default 900): a test that stops converging
/// then fails CI with its log within minutes, instead of holding the
/// tests queued behind `serial()` until the job's timeout.
struct Watchdog {
    done: std::sync::Arc<AtomicBool>,
    name: String,
    started: Instant,
}

impl Watchdog {
    fn start() -> Self {
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let budget = Duration::from_secs(env_u64("LEEP_CRASH_BUDGET_SECS", 900));
        let name = std::thread::current()
            .name()
            .unwrap_or("crash test")
            .to_string();
        let started = Instant::now();
        progress!("{name}: started, budget {budget:?}");
        let (flag, who) = (done.clone(), name.clone());
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                if started.elapsed() > budget {
                    progress!("{who} ran past its {budget:?} budget; ending the test binary");
                    std::process::exit(101);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Watchdog {
            done,
            name,
            started,
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        progress!(
            "{}: done in {:.1}s",
            self.name,
            self.started.elapsed().as_secs_f64()
        );
    }
}

fn step_for(agent: &str, k: usize, rng: &mut Rng) -> Step {
    let pad: String = (0..rng.below(40)).map(|_| 'x').collect();
    Step {
        path: format!("{agent}/step-{k:04}.txt"),
        body: format!("{agent} step {k}\n{pad}\n"),
        msg: format!("{agent}-s{k}"),
    }
}

fn expect(what: &str, got: (u16, Vec<u8>), ok: &[u16]) -> Result<Vec<u8>, String> {
    if ok.contains(&got.0) {
        Ok(got.1)
    } else {
        Err(format!(
            "{} {what}: {}",
            got.0,
            String::from_utf8_lossy(&got.1)
        ))
    }
}

/// A land that was sent and whose answer never came.
struct Pending {
    tip: ChangesetId,
    /// Whether the land has an id: a repeat is then answered from the
    /// ref's record (ADR 0057), and without one from its history.
    keyed: bool,
    /// The `POST /v1/submit` body it was sent in (ADR 0150): sent again
    /// whole, as it may have been lost before anything of it was stored.
    submit: Option<Vec<u8>>,
}

/// Upload, commit a stack on today's head and land it. Uploads and commits
/// are idempotent, so a failure before the land is answered by doing them
/// again. Once a land is sent, `pending` holds its changeset and later
/// attempts land that same changeset: a land whose answer was lost (a hang-up,
/// a restart, a 408) may have applied, and only the same changeset lets the
/// server see that it did. Rebuilding on the new head would land it twice.
/// With `hang_up` set, the numbered request is abandoned a few microseconds
/// after it is sent, like a client timing out, and the attempt reports failure.
/// With `submit`, the last step goes with its file and its land in one request;
/// with `keyed`, the land has an id.
fn http_attempt(
    addr: SocketAddr,
    steps: &[Step],
    hang_up: Option<(usize, Duration)>,
    Way { submit, keyed }: Way,
    pending: &mut Option<Pending>,
) -> Result<ChangesetId, String> {
    let sent = std::cell::Cell::new(0);
    let req = |m: &str, p: &str, b: &[u8]| {
        let n = sent.get();
        sent.set(n + 1);
        if let Some((at, after)) = hang_up.filter(|(at, _)| *at == n) {
            http_abandon(addr, m, p, b, after);
            return Err(format!("{p}: abandoned request {at}: connection reset"));
        }
        http(addr, m, p, b).map_err(|e| format!("{p}: {e}"))
    };
    if pending.is_some() {
        return land_once(&req, pending);
    }
    let head: RefResponse = serde_json::from_slice(&expect(
        "get ref",
        req("GET", "/v1/refs/main", b"")?,
        &[200],
    )?)
    .map_err(|e| e.to_string())?;
    let mut parent = head.target;
    for (i, s) in steps.iter().enumerate() {
        let h = Hash::of_blob(s.body.as_bytes());
        let whole = submit && i + 1 == steps.len();
        if !whole {
            expect(
                "put blob",
                req("PUT", &format!("/v1/blobs/{h}"), s.body.as_bytes())?,
                &[204],
            )?;
        }
        let cs = Changeset {
            parents: parent.into_iter().collect(),
            author: "e2e-http".into(),
            timestamp: 1_700_000_000,
            message: s.msg.clone(),
            changes: BTreeMap::from([(
                RepoPath::new(s.path.as_str()).unwrap(),
                FileChange::Modify {
                    content: h,
                    kind: FileKind::Regular,
                    size: s.body.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        };
        if whole {
            let tip = cs.id();
            let mut files = leep_core::blob_batch::Encoder::new();
            files.blob(&h, s.body.as_bytes());
            let body = leep_core::submit::encode(&leep_core::submit::Parts {
                changeset: &serde_json::to_vec(&cs).unwrap(),
                land: Some(&serde_json::to_vec(&land_of(tip, keyed)).unwrap()),
                files: &files.finish(),
            })
            .unwrap();
            *pending = Some(Pending {
                tip,
                keyed,
                submit: Some(body),
            });
            return land_once(&req, pending);
        }
        let made: CreateChangesetResponse = serde_json::from_slice(&expect(
            "create changeset",
            req("POST", "/v1/changesets", &serde_json::to_vec(&cs).unwrap())?,
            &[200],
        )?)
        .map_err(|e| e.to_string())?;
        parent = Some(made.id);
    }
    let tip = parent.expect("a stack has a step");
    *pending = Some(Pending {
        tip,
        keyed,
        submit: None,
    });
    land_once(&req, pending)
}

fn land_of(tip: ChangesetId, keyed: bool) -> LandRequest {
    LandRequest {
        changeset: tip,
        target_ref: "main".into(),
        create: None,
        land_id: keyed
            .then(|| LandId::from_bytes(&tip.0.as_bytes()[..LandId::MIN_LEN]).expect("16 bytes")),
    }
}

/// How an agent lands: whether whole (ADR 0150), and whether under a land id.
/// Four agents in a row land in the four ways.
#[derive(Clone, Copy)]
struct Way {
    submit: bool,
    keyed: bool,
}

impl Way {
    fn of(agent: usize) -> Way {
        Way {
            submit: agent % 2 == 1,
            keyed: agent % 4 >= 2,
        }
    }
}

fn land_once(
    req: &impl Fn(&str, &str, &[u8]) -> Result<(u16, Vec<u8>), String>,
    pending: &mut Option<Pending>,
) -> Result<ChangesetId, String> {
    let sent = pending.as_ref().expect("a land to send");
    let got = match &sent.submit {
        Some(body) => req("POST", "/v1/submit", body)?,
        None => {
            let land = serde_json::to_vec(&land_of(sent.tip, sent.keyed)).unwrap();
            req("POST", "/v1/land", &land)?
        }
    };
    let whole = sent.submit.is_some();
    let body = expect("land", got, &[200]).inspect_err(|why| {
        // The stack never landed (a landed copy keeps its blobs alive), so
        // its blobs may be collected: upload and commit it again.
        if why.contains("missing blob") {
            *pending = None;
        }
    })?;
    let resp: LandResponse = match whole {
        true => serde_json::from_slice::<SubmitResponse>(&body)
            .map(|r| r.land.expect("a submit with a land answers it").answer),
        false => serde_json::from_slice(&body),
    }
    .map_err(|e| e.to_string())?;
    match resp {
        LandResponse::Landed { landed, .. } => Ok(landed),
        LandResponse::Conflicts { .. } => panic!("agents write disjoint files, yet: {resp:?}"),
    }
}

fn http_agent(n: usize, seed: u64, addr: SocketAddr, shared: &Shared) {
    let who = format!("http-{n}");
    let mut rng = Rng::new(seed ^ ((n as u64 + 1) * 0x9E37));
    let mut k = 0;
    while !shared.stop.load(Ordering::Relaxed) {
        shared.hold();
        let steps: Vec<Step> = (0..1 + rng.below(2))
            .map(|_| {
                k += 1;
                step_for(&who, k, &mut rng)
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut pending = None;
        let way = Way::of(n);
        let landed = loop {
            // One attempt in four hangs up on a request of its own.
            let hang_up = (rng.below(4) == 0).then(|| {
                let requests = 2 * (steps.len() - usize::from(way.submit));
                let at = 1 + rng.below(1 + requests + 1);
                (at, Duration::from_micros(rng.below(8000) as u64))
            });
            match http_attempt(addr, &steps, hang_up, way, &mut pending) {
                Ok(id) => break id,
                Err(why) => {
                    shared.note_retry(&why);
                    assert!(Instant::now() < deadline, "{who} is stuck: {why}");
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        shared
            .confirmed
            .lock()
            .unwrap()
            .push(Confirmed { steps, landed });
    }
}

/// A real `leep` client: a fresh working copy per step, `commit`, then `land`
/// until the server answers. A land whose answer was lost is asked again.
fn cli_agent(n: usize, seed: u64, client: &Client, root: &Path, shared: &Shared) {
    let who = format!("cli-{n}");
    let mut rng = Rng::new(seed ^ ((n as u64 + 77) * 0x51ED));
    let mut k = 0;
    while !shared.stop.load(Ordering::Relaxed) {
        shared.hold();
        k += 1;
        let step = step_for(&who, k, &mut rng);
        let deadline = Instant::now() + Duration::from_secs(120);
        let stuck = |what: &str| panic!("{who} is stuck at {what}");
        let mut attempt = 0;
        let wc = loop {
            attempt += 1;
            let wc = root.join(format!("{who}-{k}-{attempt}"));
            if client
                .run(root, &["init", wc.to_str().unwrap()])
                .status
                .success()
            {
                break wc;
            }
            if Instant::now() > deadline {
                stuck("init");
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        write(&wc, &step.path, &step.body);
        while !client
            .run(&wc, &["commit", "-m", &step.msg])
            .status
            .success()
        {
            if Instant::now() > deadline {
                stuck("commit");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let landed = loop {
            let out = client.run(&wc, &["--json", "land"]);
            if out.status.success() {
                let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
                break v["landed"]
                    .as_str()
                    .unwrap()
                    .parse::<ChangesetId>()
                    .unwrap();
            }
            assert_ne!(out.status.code(), Some(1), "{}", stdout(&out));
            shared.note_retry(&stderr(&out));
            if Instant::now() > deadline {
                stuck("land");
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        shared.confirmed.lock().unwrap().push(Confirmed {
            steps: vec![step],
            landed,
        });
        let _ = std::fs::remove_dir_all(&wc);
    }
}

fn open_repo(stores: &Stores) -> Repo {
    let blobs = leep_store::open_blob_store(&stores.blobs).expect("blob store");
    let meta = common_block_on(leep_meta::open_meta_store(&stores.meta)).expect("meta store");
    Repo::new(blobs, meta)
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    })
}

fn common_block_on<F: std::future::Future>(f: F) -> F::Output {
    runtime().block_on(f)
}

/// Everything the invariants say about a store, checked from outside the
/// server. `tag` names the backend, seed and round in every message.
fn check_store(tag: &str, stores: &Stores, shared: &Shared, live: bool) {
    check_store_with(tag, stores, shared, live, false);
}

/// [`check_store`] under live traffic, reading the trees of only the
/// changesets no earlier check read. A full check is linear in the store,
/// and agents landing through it grow the store in proportion to its
/// length, so full checks under traffic stop converging on a slow runner.
/// What an earlier check proved stays checked by the next full one.
fn check_store_live_new(tag: &str, stores: &Stores, shared: &Shared) {
    check_store_with(tag, stores, shared, true, true);
}

fn check_store_with(tag: &str, stores: &Stores, shared: &Shared, live: bool, only_new: bool) {
    let started = Instant::now();
    let repo = open_repo(stores);
    // The lands clients were told succeeded, taken before any ref is read:
    // under live traffic a land confirmed after `main` was read need not
    // be in what was read, but one confirmed before must be.
    let landed: Vec<ChangesetId> = shared
        .confirmed
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.landed)
        .collect();
    common_block_on(async {
        let meta = repo.meta();
        let refs = meta.list_refs().await.unwrap();

        // Every changeset ever stored still has its tree and its blobs.
        let mut after = None;
        let mut all = Vec::new();
        loop {
            let page = meta.list_changesets(after, 500).await.unwrap();
            let Some(last) = page.last().copied() else {
                break;
            };
            after = Some(last);
            all.extend(page);
        }
        let mut blobs_ok: HashSet<Hash> = HashSet::new();
        let read_before = std::mem::take(&mut *shared.trees_read.lock().unwrap());
        for id in &all {
            if only_new && read_before.contains(id) {
                continue;
            }
            let files = repo
                .list_files(*id, "")
                .await
                .unwrap_or_else(|e| panic!("[{tag}] tree of {id} is unreadable: {e}"));
            for f in files {
                if blobs_ok.insert(f.content) {
                    assert!(
                        repo.blobs().contains(&f.content).await.unwrap(),
                        "[{tag}] {id}:{} lost its blob {}",
                        f.path,
                        f.content
                    );
                }
            }
        }

        shared
            .trees_read
            .lock()
            .unwrap()
            .extend(all.iter().copied());
        let read = if only_new {
            all.iter().filter(|id| !read_before.contains(id)).count()
        } else {
            all.len()
        };
        progress!(
            "[{tag}] read the trees of {read} of {} changesets in {:.1}s",
            all.len(),
            started.elapsed().as_secs_f64()
        );

        // Every ref reaches only changesets that exist.
        for (name, head) in &refs {
            let mut seen = HashSet::from([*head]);
            let mut stack = vec![*head];
            while let Some(id) = stack.pop() {
                let cs = repo
                    .get_changeset(id)
                    .await
                    .unwrap_or_else(|e| panic!("[{tag}] {name}: history lost {id}: {e}"));
                for p in cs.parents {
                    if seen.insert(p) {
                        stack.push(p);
                    }
                }
            }
        }

        // The ref log replays to the refs, entry by entry. Against a running
        // server the log is read before the refs, so it may only be behind.
        let mut log = meta.ref_log(None, None, usize::MAX >> 1).await.unwrap();
        log.reverse();
        let refs = meta.list_refs().await.unwrap();
        let mut replay: BTreeMap<String, ChangesetId> = BTreeMap::new();
        for e in &log {
            assert_eq!(
                replay.get(&e.name).copied(),
                e.old,
                "[{tag}] ref log entry {} of {} does not continue the one before",
                e.seq,
                e.name
            );
            match e.new {
                Some(n) => replay.insert(e.name.clone(), n),
                None => replay.remove(&e.name),
            };
        }
        if live {
            for (name, logged) in &replay {
                let now = refs.get(name).copied().unwrap_or(*logged);
                assert!(
                    repo.is_ancestor(*logged, now).await.unwrap(),
                    "[{tag}] ref {name} is behind its log"
                );
            }
        } else {
            assert_eq!(
                replay, refs,
                "[{tag}] the ref log does not replay to the refs"
            );
        }

        // Every land a client was told succeeded is in history.
        if let Some(head) = refs.get("main") {
            for id in landed {
                assert!(
                    repo.is_ancestor(id, *head).await.unwrap(),
                    "[{tag}] {id} was reported landed but is not in main's history"
                );
            }
        }
    });
}

/// `leep-server verify` finds the store sound (ADR 0025): everything
/// reachable is intact, the ref log replays to the refs and, with `--full`,
/// every derived row equals its recomputation. A kill or a collect at any
/// point must leave it so.
fn verify_clean(tag: &str, stores: &Stores, extra: &[&str]) {
    let out = Command::new(bin("leep-server"))
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs, "verify"])
        .args(extra)
        .env("RUST_LOG", "warn")
        .output_locked()
        .expect("spawn leep-server verify");
    assert!(
        out.status.success(),
        "[{tag}] verify {extra:?} exited {}\n--- stdout\n{}\n--- stderr\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn gc_output(stores: &Stores, args: &[&str]) -> std::process::Output {
    Command::new(bin("leep-server"))
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs, "gc"])
        .args(args)
        .env("RUST_LOG", "warn")
        .output_locked()
        .expect("spawn leep-server gc")
}

fn gc_ok(tag: &str, stores: &Stores, args: &[&str]) -> String {
    let out = gc_output(stores, args);
    assert!(
        out.status.success(),
        "[{tag}] gc {args:?} failed\n{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    stdout(&out)
}

/// With the server dead (so a zero fence is justified, ADR 0012): kill
/// `gc collect` partway through a large delete, check nothing reachable went,
/// and finish the job. Returns the planted blobs for a re-upload check.
fn kill_collect_midway(
    tag: &str,
    stores: &Stores,
    root: &Path,
    rng: &mut Rng,
    round: u64,
) -> (Vec<Vec<u8>>, u32) {
    let blobs_dir = root.join("data/blobs");
    let planted: Vec<Vec<u8>> = (0..PLANTED)
        .map(|i| format!("planted orphan {round} {i}").into_bytes())
        .collect();
    for data in &planted {
        plant_orphan(&blobs_dir, data);
    }
    let t = Instant::now();
    gc_ok(tag, stores, &["condemn", "--grace", "0"]);
    progress!("[{tag}] condemn took {:.1}s", t.elapsed().as_secs_f64());
    let mut child = Command::new(bin("leep-server"))
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs, "gc"])
        .args(["collect", "--fence", "0s", "--unsafe-no-fence"])
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_locked()
        .expect("spawn gc collect");
    let pid = child.id();
    // Kill once a seeded number of blobs are gone, so the kill lands inside
    // the delete loop however long the mark phase takes on a long history.
    let target = 1 + rng.below(PLANTED - 5);
    let gone = || {
        planted
            .iter()
            .filter(|d| !planted_path(&blobs_dir, d).exists())
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while gone() < target && child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = child.try_wait().unwrap().is_some();
    let _ = child.kill();
    let _ = child.wait();
    progress!(
        "[{tag}] killed gc collect {} ({} of {} planted blobs left)",
        if finished {
            "after it finished"
        } else {
            "mid-run"
        },
        PLANTED - gone(),
        PLANTED
    );
    (planted, pid)
}

fn planted_path(blobs_dir: &Path, data: &[u8]) -> std::path::PathBuf {
    let hex = Hash::of_blob(data).to_hex();
    blobs_dir.join(&hex[..2]).join(&hex[2..])
}

fn plant_orphan(blobs_dir: &Path, data: &[u8]) {
    let path = planted_path(blobs_dir, data);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn run_crash_rounds(backend: &str, meta_url: Option<String>) {
    run_crash_rounds_with(backend, meta_url, &[]);
}

/// [`run_crash_rounds`] with the server started with `extra` flags too.
fn run_crash_rounds_with(backend: &str, meta_url: Option<String>, extra: &[&str]) -> u64 {
    run_crash_rounds_prepared(backend, meta_url, extra, |_| {}, |_| {})
}

/// [`run_crash_rounds_with`], with `prepare` run on the stores before the
/// first server starts and `after` once the rounds passed.
fn run_crash_rounds_prepared(
    backend: &str,
    meta_url: Option<String>,
    extra: &[&str],
    prepare: impl FnOnce(&Stores),
    after: impl FnOnce(&Stores),
) -> u64 {
    run_crash_rounds_aimed(backend, meta_url, extra, None, prepare, after).0
}

/// Kills aimed at a step the server logs: after each round's seeded wait,
/// the kill waits (up to [`AIM_WAIT`]) for a new `start` line in the
/// server's log and comes at once. A kill landed inside the step when none
/// of the `end` lines (it finished, or stopped) follows the last `start`.
struct Aim {
    rust_log: &'static str,
    start: &'static str,
    end: &'static [&'static str],
}

const AIM_WAIT: Duration = Duration::from_secs(15);

/// The server's log from byte `from` on.
fn log_from(path: &Path, from: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        if f.seek(SeekFrom::Start(from)).is_ok() {
            let _ = f.read_to_end(&mut bytes);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Kill `server` as `aim` says; whether the kill landed inside the step.
fn aimed_kill(server: &mut Server, aim: &Aim) -> bool {
    let path = server.log_path().to_path_buf();
    let from = std::fs::metadata(&path).map_or(0, |m| m.len());
    let deadline = Instant::now() + AIM_WAIT;
    while Instant::now() < deadline && !log_from(&path, from).contains(aim.start) {
        std::thread::sleep(Duration::from_millis(1));
    }
    server.kill();
    let text = log_from(&path, from);
    let hit = text
        .rfind(aim.start)
        .is_some_and(|i| !aim.end.iter().any(|e| text[i..].contains(e)));
    if !hit {
        let tail: Vec<&str> = text.lines().rev().take(6).collect();
        progress!("missed the aimed step; the log ended with {tail:#?}");
    }
    hit
}

/// [`run_crash_rounds_prepared`] with the kills aimed by `aim`; also
/// returns how many kills landed inside its step.
fn run_crash_rounds_aimed(
    backend: &str,
    meta_url: Option<String>,
    extra: &[&str],
    aim: Option<&Aim>,
    prepare: impl FnOnce(&Stores),
    after: impl FnOnce(&Stores),
) -> (u64, u64) {
    let _g = serial();
    let _w = Watchdog::start();
    let seed = env_u64("LEEP_CRASH_SEED", DEFAULT_SEED);
    let rounds = env_u64("LEEP_CRASH_ROUNDS", 3);
    let http_agents = env_u64("LEEP_CRASH_AGENTS", 6) as usize;
    let started = Instant::now();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = match meta_url {
        Some(url) => Stores::with_meta(&root.join("data"), url),
        None => Stores::sqlite(&root.join("data")),
    };
    prepare(&stores);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crash_rounds(
            backend,
            seed,
            rounds,
            http_agents,
            root,
            &stores,
            extra,
            aim,
        )
    }));
    let (not_admitted, inside) = match outcome {
        Ok(n) => {
            after(&stores);
            n
        }
        Err(e) => {
            progress!(
                "crash test failed: backend {backend}, LEEP_CRASH_SEED={seed}, rounds {rounds}, \
                 flags {extra:?}"
            );
            std::panic::resume_unwind(e);
        }
    };
    progress!(
        "[{backend}] {rounds} kills ({inside} aimed inside), seed {seed:#x}, {not_admitted} \
         lands not admitted, {:.1}s",
        started.elapsed().as_secs_f64()
    );
    (not_admitted, inside)
}

#[allow(clippy::too_many_arguments)]
fn crash_rounds(
    backend: &str,
    seed: u64,
    rounds: u64,
    http_agents: usize,
    root: &Path,
    stores: &Stores,
    extra: &[&str],
    aim: Option<&Aim>,
) -> (u64, u64) {
    let mut server_args = vec!["--request-timeout", REQUEST_TIMEOUT];
    server_args.extend_from_slice(extra);
    let rust_log = aim.map_or("warn", |a| a.rust_log);
    let mut server = Server::start_logged(0, stores, root, &server_args, rust_log);
    // Restarts bind the same address again: clients keep their URL.
    let port = server.addr.port();
    let mut inside = 0u64;
    let client = Client::new(&server.url, &root.join("cache"));
    let addr = server.addr;
    let shared = Shared::default();
    let mut rng = Rng::new(seed);
    let mut planted: Vec<Vec<u8>> = Vec::new();
    // The killed collect, whose gc lease the recovery lets lapse.
    let mut killed_gc = 0u32;

    std::thread::scope(|s| {
        // A failed check unwinds out of this closure; the agents must stop
        // too, or the scope waits for them forever instead of failing.
        let _stop = StopOnDrop(&shared.stop);
        for n in 0..http_agents {
            let shared = &shared;
            s.spawn(move || http_agent(n, seed, addr, shared));
        }
        for n in 0..CLI_AGENTS {
            let (shared, client) = (&shared, &client);
            let dir = root.join("wcs");
            std::fs::create_dir_all(&dir).unwrap();
            s.spawn(move || cli_agent(n, seed, client, &dir, shared));
        }

        let mut live_gc: Option<std::process::Child> = None;
        for round in 0..rounds {
            let tag = format!("{backend} seed {seed:#x} round {round}");
            let confirmed_before = shared.confirmed.lock().unwrap().len();
            // Traffic for a seeded moment, then the plug is pulled.
            std::thread::sleep(Duration::from_millis(500 + rng.below(900) as u64));
            if let Some(mut gc) = live_gc.take() {
                // Let the fenced run that overlapped this traffic finish.
                let st = gc.wait().unwrap();
                assert!(st.success(), "[{tag}] live gc failed");
            }
            match aim {
                Some(a) => {
                    // New work pauses while the kill waits: the store does
                    // not grow meanwhile, and the trees of the last lands
                    // are written, so the walk reaches them.
                    shared.pause.store(true, Ordering::Relaxed);
                    let hit = aimed_kill(&mut server, a);
                    inside += u64::from(hit);
                    progress!("[{tag}] the kill landed inside the aimed step: {hit}");
                }
                None => server.kill(),
            }
            check_store(&format!("{tag}, after SIGKILL"), stores, &shared, false);
            verify_clean(&format!("{tag}, after SIGKILL"), stores, &[]);

            // The server is down, so a zero fence is safe here: collect
            // everything unreferenced and prove nothing else went.
            match round % 3 {
                0 => {
                    let dry = gc_ok(&tag, stores, &["--dry-run", "--grace", "0"]);
                    assert!(dry.contains("would condemn"), "[{tag}] {dry}");
                    check_store(&format!("{tag}, after dry run"), stores, &shared, false);
                    gc_ok(
                        &tag,
                        stores,
                        &["--grace", "0", "--fence", "0s", "--unsafe-no-fence"],
                    );
                    check_store(&format!("{tag}, after offline gc"), stores, &shared, false);
                }
                1 => {
                    (planted, killed_gc) = kill_collect_midway(&tag, stores, root, &mut rng, round);
                    check_store(
                        &format!("{tag}, after killed collect"),
                        stores,
                        &shared,
                        false,
                    );
                    verify_clean(
                        &format!("{tag}, after killed collect"),
                        stores,
                        &["--rehash"],
                    );
                }
                _ => {}
            }

            server = Server::start_logged(port, stores, root, &server_args, rust_log);
            shared.pause.store(false, Ordering::Relaxed);
            if !planted.is_empty() {
                // The killed collect's gc lease lapses after 60 s; agents
                // pause meanwhile, so later rounds see the history they
                // would have without the wait.
                shared.pause.store(true, Ordering::Relaxed);
                recover_planted(&tag, stores, addr, &planted, killed_gc);
                planted.clear();
                check_store(&format!("{tag}, after recovery"), stores, &shared, true);
                shared.pause.store(false, Ordering::Relaxed);
            }
            if round % 3 == 2 {
                // A fenced run beside live traffic, as an operator would.
                live_gc = Some(
                    Command::new(bin("leep-server"))
                        .args(["--meta", &stores.meta, "--blobs", &stores.blobs, "gc"])
                        .args(["--grace", "0", "--fence", LIVE_FENCE, "--unsafe-fence"])
                        .env("RUST_LOG", "warn")
                        .stdout(Stdio::null())
                        .spawn_locked()
                        .expect("spawn gc"),
                );
            }
            let confirmed_now = shared.confirmed.lock().unwrap().len();
            progress!(
                "[{tag}] {confirmed_now} lands confirmed so far ({} during the last round)",
                confirmed_now - confirmed_before
            );
        }
        if let Some(mut gc) = live_gc.take() {
            assert!(gc.wait().unwrap().success(), "live gc failed");
        }
        // Let the agents finish what they started against a healthy server.
        std::thread::sleep(Duration::from_millis(400));
        shared.stop.store(true, Ordering::Relaxed);
    });

    let tag = format!("{backend} seed {seed:#x} final");
    check_store(&tag, stores, &shared, false);
    let odd = shared.odd.lock().unwrap();
    assert!(
        odd.is_empty(),
        "[{tag}] unexpected answers: {:?}",
        &odd[..odd.len().min(5)]
    );
    drop(odd);
    verify_exact(&tag, stores, &shared);
    verify_through_server(&tag, root, &client, &shared);
    verify_clean(&tag, stores, &["--full", "--rehash"]);
    drop(server);
    let n = *shared.not_admitted.lock().unwrap();
    (n, inside)
}

/// After a killed collect: finish it (once the killed run's gc lease has
/// lapsed), then every planted blob must be
/// gone, and uploading the same bytes again must work (after at most one more
/// collect for a blob caught between "deleting" and "deleted", ADR 0012).
fn recover_planted(
    tag: &str,
    stores: &Stores,
    addr: SocketAddr,
    planted: &[Vec<u8>],
    killed_gc: u32,
) {
    let t = Instant::now();
    lapse_leases_of_logged(tag, stores, killed_gc);
    let done = gc_after_lease(
        tag,
        stores,
        &["collect", "--fence", "0s", "--unsafe-no-fence"],
    );
    progress!(
        "[{tag}] finishing collect took {:.1}s",
        t.elapsed().as_secs_f64()
    );
    let blobs_dir = Path::new(stores.blobs.strip_prefix("file://").unwrap());
    let left: Vec<_> = planted
        .iter()
        .filter(|d| planted_path(blobs_dir, d).exists())
        .collect();
    assert!(
        left.is_empty(),
        "[{tag}] {} planted blobs survive collect:\n{done}",
        left.len()
    );
    let mut retried = false;
    for data in planted.iter().step_by(7) {
        let h = Hash::of_blob(data);
        let put = || http(addr, "PUT", &format!("/v1/blobs/{h}"), data).expect("put");
        let mut status = put().0;
        if status == 409 && !retried {
            retried = true;
            gc_after_lease(
                tag,
                stores,
                &["collect", "--fence", "0s", "--unsafe-no-fence"],
            );
            status = put().0;
        }
        assert!(
            status == 204 || status == 409,
            "[{tag}] upload of a collected blob answered {status}"
        );
        if status == 409 {
            // Several blobs can be in that state; one collect closes them all.
            gc_after_lease(
                tag,
                stores,
                &["collect", "--fence", "0s", "--unsafe-no-fence"],
            );
            assert_eq!(put().0, 204, "[{tag}] blob still blocked after a collect");
        }
    }
}

/// Every commit once, every file as written, one ref move per land.
fn verify_exact(tag: &str, stores: &Stores, shared: &Shared) {
    let repo = open_repo(stores);
    common_block_on(async {
        let confirmed: Vec<Vec<Step>> = shared
            .confirmed
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.steps.clone())
            .collect();
        let head = repo
            .meta()
            .get_ref("main")
            .await
            .unwrap()
            .expect("main exists");
        let mut seen = HashSet::from([head]);
        let mut stack = vec![head];
        let mut messages: HashMap<String, u32> = HashMap::new();
        while let Some(id) = stack.pop() {
            let cs = repo.get_changeset(id).await.unwrap();
            // History a test planted before the agents started.
            if !cs.message.starts_with(PLANTED_MSG) {
                *messages.entry(cs.message).or_default() += 1;
            }
            for p in cs.parents {
                if seen.insert(p) {
                    stack.push(p);
                }
            }
        }
        let dups: Vec<_> = messages.iter().filter(|(_, n)| **n > 1).collect();
        assert!(dups.is_empty(), "[{tag}] landed more than once: {dups:?}");
        let steps: Vec<&Step> = confirmed.iter().flatten().collect();
        assert_eq!(
            messages.len(),
            steps.len(),
            "[{tag}] history has {} commits, clients landed {}",
            messages.len(),
            steps.len()
        );
        for s in &steps {
            assert!(
                messages.contains_key(&s.msg),
                "[{tag}] {} is not in history",
                s.msg
            );
            let (_, data) = repo
                .read_file(head, &RepoPath::new(s.path.as_str()).unwrap())
                .await
                .unwrap_or_else(|e| panic!("[{tag}] {}: {e}", s.path))
                .unwrap_or_else(|| panic!("[{tag}] {} is missing at main", s.path));
            assert_eq!(&data[..], s.body.as_bytes(), "[{tag}] {}", s.path);
        }
        let mut moves = repo
            .meta()
            .ref_log(Some("main"), None, usize::MAX >> 1)
            .await
            .unwrap();
        // Not the move that put planted history on `main`.
        let mut lands = Vec::new();
        for m in moves.drain(..) {
            let planted = match m.new {
                Some(id) => repo
                    .get_changeset(id)
                    .await
                    .unwrap()
                    .message
                    .starts_with(PLANTED_MSG),
                None => false,
            };
            if !planted {
                lands.push(m);
            }
        }
        let moves = lands;
        assert_eq!(
            moves.len(),
            confirmed.len(),
            "[{tag}] {} ref moves for {} lands: a retried land moved the ref again",
            moves.len(),
            confirmed.len()
        );
    });
}

/// The same data, read back the way a client would after the chaos.
fn verify_through_server(tag: &str, root: &Path, client: &Client, shared: &Shared) {
    let wc = root.join("fresh");
    client.ok(root, &["init", wc.to_str().unwrap()]);
    client.ok(&wc, &["sync"]);
    for c in shared.confirmed.lock().unwrap().iter() {
        for s in &c.steps {
            assert_eq!(
                std::fs::read_to_string(wc.join(&s.path)).unwrap_or_default(),
                s.body,
                "[{tag}] {} through the server",
                s.path
            );
        }
    }
}

#[test]
fn killed_server_and_gc_lose_nothing_sqlite() {
    run_crash_rounds("sqlite", None);
}

#[test]
fn killed_server_and_gc_lose_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_crash_rounds("postgres", Some(db.url.clone()));
    drop(db);
}

/// ADR 0060, section 2: a bound of one batch, so the queue is full whenever
/// a batch replays and agents are refused and resend (the HTTP agents
/// without land ids). The server is killed with its queue full; every
/// commit lands once, with one ref move per land.
const FULL_QUEUE: &[&str] = &["--land-queue-batches", "1"];

#[test]
fn killed_server_with_a_full_land_queue_loses_nothing_sqlite() {
    let refused = run_crash_rounds_with("sqlite, full queue", None, FULL_QUEUE);
    assert!(refused > 0, "no land was refused: the queue never filled");
}

#[test]
fn killed_server_with_a_full_land_queue_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    let refused = run_crash_rounds_with("postgres, full queue", Some(db.url.clone()), FULL_QUEUE);
    assert!(refused > 0, "no land was refused: the queue never filled");
    drop(db);
}

/// ADR 0072: batches of two, pipelined, so the agents' lands make many
/// batches and a kill often lands while one batch commits and the next is
/// staged on it. Every commit lands once, with one ref move per land.
const PIPELINED: &[&str] = &["--land-pipeline", "on", "--land-max-batch", "2"];

#[test]
fn killed_server_with_pipelined_batches_loses_nothing_sqlite() {
    run_crash_rounds_with("sqlite, pipelined", None, PIPELINED);
}

#[test]
fn killed_server_with_pipelined_batches_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_crash_rounds_with("postgres, pipelined", Some(db.url.clone()), PIPELINED);
    drop(db);
}

/// ADR 0100: the automatic delta repack runs at every background tick
/// (one object waiting is enough), so kills land while it walks history,
/// writes, publishes or waits for its cleanup, beside lands and the live
/// gc of the rounds. Nothing is lost and every store verifies.
const AUTO_REPACK: &[&str] = &[
    "--background-repack-interval",
    "1s",
    "--auto-repack-objects",
    "1",
    "--auto-repack-check-interval",
    "0",
];

#[test]
fn killed_server_with_eager_auto_repack_loses_nothing_sqlite() {
    run_crash_rounds_with("sqlite, auto repack", None, AUTO_REPACK);
}

#[test]
fn killed_server_with_eager_auto_repack_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_crash_rounds_with("postgres, auto repack", Some(db.url.clone()), AUTO_REPACK);
    drop(db);
}

/// ADR 0107: the eager automatic repack with consolidation at any gain
/// (the ratio's floor is a byte) and a short fence, so one follows nearly
/// every delta run (the agents' tree nodes have bases in older packs), and
/// each kill waits for the next to start: kills land
/// while a consolidation walks or rewrites the delta packs (at least one
/// must), or once it waits for its cleanup. Nothing is lost and every
/// store verifies.
const CONSOLIDATE: &[&str] = &[
    "--background-repack-interval",
    "1s",
    "--auto-repack-objects",
    "1",
    "--auto-repack-check-interval",
    "0",
    "--auto-repack-consolidate-ratio",
    "1000000000000",
    // Cleanups wait out a short fence (above the 2 s request timeout), so
    // they do not pile up past the pending cap and hold consolidations
    // for a minute at a time.
    "--background-repack-fence",
    "3s",
];

const CONSOLIDATING: Aim = Aim {
    rust_log: "warn,leep_server::background_repack=debug",
    start: "starting a consolidation of delta packs",
    // Published, or stopped: another repack held the store, or it failed.
    end: &[
        "consolidated delta packs",
        "consolidation of delta packs skipped",
        "consolidation of delta packs failed",
    ],
};

fn consolidation_rounds(backend: &str, meta_url: Option<String>) {
    let (_, inside) = run_crash_rounds_aimed(
        backend,
        meta_url,
        CONSOLIDATE,
        Some(&CONSOLIDATING),
        |_| {},
        |_| {},
    );
    assert!(
        inside > 0,
        "[{backend}] no kill landed inside a consolidation"
    );
}

#[test]
fn killed_server_with_eager_consolidation_loses_nothing_sqlite() {
    consolidation_rounds("sqlite, consolidation", None);
}

#[test]
fn killed_server_with_eager_consolidation_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    consolidation_rounds("postgres, consolidation", Some(db.url.clone()));
    drop(db);
}

/// ADR 0101: the automatic changeset compaction looks every second, over
/// a store that starts with 300 changesets on `main` (rows a
/// dictionary pays for), in batches of eight, so kills land while it
/// trains, stores a dictionary or rewrites rows (each server's first pass
/// covers every row), beside lands. Nothing is lost and every store
/// verifies (every changeset is read back through the codec).
const AUTO_COMPACT: &[&str] = &[
    "--auto-compact-interval",
    "1s",
    "--auto-compact-min-rows",
    "2",
    "--auto-compact-batch",
    "8",
];

#[test]
fn killed_server_with_eager_auto_compaction_loses_nothing_sqlite() {
    run_crash_rounds_prepared(
        "sqlite, auto compaction",
        None,
        AUTO_COMPACT,
        |s| {
            plant_compactable(s);
        },
        compacted,
    );
}

/// The compaction ran: a dictionary exists and most rows use one.
fn compacted(stores: &Stores) {
    let (plain, packed, dicts) = row_encodings(stores);
    progress!("after the rounds: {plain} plain rows, {packed} compressed, {dicts} dictionaries");
    assert!(
        dicts >= 1 && packed >= 300,
        "{plain} plain, {packed} compressed, {dicts} dictionaries"
    );
}

/// The start of the messages of changesets [`plant_compactable`] writes,
/// which [`verify_exact`] does not count as lands.
const PLANTED_MSG: &str = "planted: ";

/// 300 changesets on `main`, with messages like real ones, so a
/// dictionary pays for itself. On `main`, not a side ref: the CLI agents
/// create `main` only in an empty repository (ADR 0036), so a store with
/// some other ref and no `main` would refuse their first land.
fn plant_compactable(stores: &Stores) -> Vec<ChangesetId> {
    gc_ok("plant", stores, &["--dry-run"]);
    let repo = open_repo(stores);
    let mut tip: Option<ChangesetId> = None;
    let mut made = Vec::new();
    for i in 0..300 {
        let id = plant_commit_with(
            &repo,
            tip,
            &format!("seed/mod{}/f{}.rs", i % 7, i % 23),
            &format!("fn f{i}() {{}}\n"),
            &format!(
                "{PLANTED_MSG}mod{}: rework f{i} so it no longer allocates\n\nThe old version \
                 copied its input on every call; this one borrows it.\n\n\
                 Signed-off-by: Dev {} <dev{}@example.org>\n",
                i % 7,
                i % 5,
                i % 5
            ),
        );
        made.push(id);
        tip = Some(id);
    }
    common_block_on(repo.meta().cas_ref("main", None, tip)).unwrap();
    made
}

#[test]
fn killed_server_with_eager_auto_compaction_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_crash_rounds_prepared(
        "postgres, auto compaction",
        Some(db.url.clone()),
        AUTO_COMPACT,
        |s| {
            plant_compactable(s);
        },
        compacted,
    );
    drop(db);
}

/// Changeset rows still plain, rows compressed, and dictionaries stored.
fn row_encodings(stores: &Stores) -> (i64, i64, i64) {
    use sqlx::Connection;
    common_block_on(async {
        let plain = "SELECT COUNT(*) FROM changesets WHERE NOT (data >= X'28B52FFD' AND data < X'28B52FFE')";
        let all = "SELECT COUNT(*) FROM changesets";
        let dicts = "SELECT COUNT(*) FROM changeset_dicts";
        let (p, a, d): (i64, i64, i64) = if stores.meta.starts_with("sqlite:") {
            let mut c = sqlx::SqliteConnection::connect(&stores.meta).await.unwrap();
            (
                sqlx::query_scalar(plain).fetch_one(&mut c).await.unwrap(),
                sqlx::query_scalar(all).fetch_one(&mut c).await.unwrap(),
                sqlx::query_scalar(dicts).fetch_one(&mut c).await.unwrap(),
            )
        } else {
            let plain = "SELECT COUNT(*) FROM changesets \
                         WHERE substring(data from 1 for 4) <> '\\x28b52ffd'::bytea";
            let mut c = sqlx::PgConnection::connect(&stores.meta).await.unwrap();
            (
                sqlx::query_scalar(plain).fetch_one(&mut c).await.unwrap(),
                sqlx::query_scalar(all).fetch_one(&mut c).await.unwrap(),
                sqlx::query_scalar(dicts).fetch_one(&mut c).await.unwrap(),
            )
        };
        (p, a - p, d)
    })
}

/// A server SIGKILLed inside a pass of its automatic compaction, after two
/// batches of rows were rewritten: the store verifies with rows of both
/// encodings, every changeset reads back, and the next server finishes the
/// pass.
fn run_compaction_kill(backend: &str, meta_url: Option<String>) {
    let _g = serial();
    let _w = Watchdog::start();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = match meta_url {
        Some(url) => Stores::with_meta(&root.join("data"), url),
        None => Stores::sqlite(&root.join("data")),
    };
    let made = plant_compactable(&stores);
    let repo = open_repo(&stores);
    let want: Vec<Changeset> = common_block_on(repo.meta().get_changesets(&made))
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect();
    drop(repo);
    let tag = format!("{backend}, compaction killed mid-pass");
    let mut server = Server::start_with(
        0,
        &stores,
        root,
        &[
            "--auto-compact-interval",
            "1s",
            "--auto-compact-batch",
            "40",
            "--debug-compact-pause-after",
            "2",
        ],
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !server
        .log_text()
        .contains("leep-compact: paused at batch 2")
    {
        assert!(
            Instant::now() < deadline,
            "[{tag}] never paused\n{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    server.kill();
    let (plain, packed, dicts) = row_encodings(&stores);
    progress!("[{tag}] SIGKILLed: {plain} plain rows, {packed} compressed, {dicts} dictionaries");
    assert_eq!(dicts, 1, "[{tag}]");
    assert!(
        plain > 0 && packed >= 80,
        "[{tag}] {plain} plain, {packed} compressed"
    );
    verify_clean(&format!("{tag}, after SIGKILL"), &stores, &["--full"]);
    let repo = open_repo(&stores);
    let got: Vec<Changeset> = common_block_on(repo.meta().get_changesets(&made))
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect();
    assert_eq!(got, want, "[{tag}] read back after the kill");
    drop(repo);
    // The next server finishes the pass.
    let server = Server::start_with(0, &stores, root, &["--auto-compact-interval", "1s"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while row_encodings(&stores).0 > 0 {
        assert!(
            Instant::now() < deadline,
            "[{tag}] the pass was not finished: {:?}\n{}",
            row_encodings(&stores),
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(server);
    assert_eq!(row_encodings(&stores), (0, made.len() as i64, 1), "[{tag}]");
    verify_clean(
        &format!("{tag}, after the next server"),
        &stores,
        &["--full"],
    );
    let repo = open_repo(&stores);
    let got: Vec<Changeset> = common_block_on(repo.meta().get_changesets(&made))
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect();
    assert_eq!(got, want, "[{tag}] read back after the pass");
}

#[test]
fn killed_auto_compaction_mid_pass_loses_nothing_sqlite() {
    run_compaction_kill("sqlite", None);
}

#[test]
fn killed_auto_compaction_mid_pass_loses_nothing_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_compaction_kill("postgres", Some(db.url.clone()));
    drop(db);
}

// ---------------------------------------------------------------------------
// Derived segments (ADR 0104 to 0106)

/// The kinds of family `changeset-v2` (ADR 0105).
const V2_KINDS: [&str; 4] = ["generation", "last_merge-v1", "root_tree", "log-filter-v1"];

/// The search kinds of family `content-v1` (ADR 0106).
const CONTENT_KINDS: [&str; 4] = [
    "blob-trigrams-v2",
    "blob-trigrams-keyframe-v2",
    "tree-trigrams-v2",
    "tree-trigrams-keyframe-v2",
];

/// The tree nodes and blobs below `id`'s tree, and the keyframes their
/// stored search rows stand on: the keys of `content-v1` a head needs.
fn content_keys(stores: &Stores, id: ChangesetId) -> (Vec<Hash>, Vec<Hash>) {
    let repo = open_repo(stores);
    common_block_on(async {
        let mut keys = Vec::new();
        let mut stack = vec![repo.root_tree(id).await.unwrap()];
        while let Some(t) = stack.pop() {
            keys.push(t);
            for e in repo.read_tree(t).await.unwrap().entries.values() {
                match *e {
                    leep_core::TreeEntry::Dir { tree } => stack.push(tree),
                    leep_core::TreeEntry::File { content, .. } => keys.push(content),
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        let mut bases = Vec::new();
        for kind in ["blob-trigrams-v2", "tree-trigrams-v2"] {
            for v in repo
                .meta()
                .get_derived_many(kind, &keys)
                .await
                .unwrap()
                .into_iter()
                .flatten()
            {
                // A patch: tag, then the keyframe's key.
                if (kind == "blob-trigrams-v2" && v.first() == Some(&2))
                    || (kind == "tree-trigrams-v2" && v.first() == Some(&4))
                {
                    bases.push(Hash(v[1..33].try_into().unwrap()));
                }
            }
        }
        bases.sort_unstable();
        bases.dedup();
        (keys, bases)
    })
}

/// Every value of the kinds both segment families hold, of `ids`, as a new
/// process reads it (rows, then segments), history parts by their content.
fn segment_values(stores: &Stores, ids: &[ChangesetId]) -> Vec<Option<Vec<u8>>> {
    let (content, bases) = content_keys(stores, *ids.last().unwrap());
    let repo = open_repo(stores);
    let keys: Vec<Hash> = ids.iter().map(|i| i.0).collect();
    common_block_on(async {
        let mut out: Vec<Option<Vec<u8>>> = repo
            .meta()
            .get_derived_many("skiplist", &keys)
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.map(|b| b.to_vec()))
            .collect();
        for v in repo
            .meta()
            .get_derived_many("history-tree-v4", &keys)
            .await
            .unwrap()
        {
            out.push(v.map(|b| {
                leep_derive::derived::history_pack::canonical(&b)
                    .unwrap()
                    .into_owned()
            }));
        }
        for kind in V2_KINDS {
            out.extend(
                repo.meta()
                    .get_derived_many(kind, &keys)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|v| v.map(|b| b.to_vec())),
            );
        }
        // The head's search rows and the keyframes they stand on.
        for kind in CONTENT_KINDS {
            let of = if kind.contains("keyframe") {
                &bases
            } else {
                &content
            };
            out.extend(
                repo.meta()
                    .get_derived_many(kind, of)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|v| v.map(|b| b.to_vec())),
            );
        }
        out
    })
}

/// How many of `ids` live segments of both changeset families hold
/// (`skiplist` and `history-tree-v4`; `generation` and `root_tree`, which
/// every changeset has; the last id counts only once `content-v1` holds
/// its head's search rows that have values and their keyframes), and the
/// rows of the ten kinds left (of the search kinds, the head's and the
/// keyframes).
fn segment_coverage(stores: &Stores, ids: &[ChangesetId]) -> (usize, u64) {
    use leep_derive::derived_segments::{
        self as ds, COL_BLOB_KEYFRAME, COL_BLOB_TRIGRAMS, COL_GENERATION, COL_HISTORY_TREE,
        COL_ROOT_TREE, COL_SKIPLIST, COL_TREE_KEYFRAME, COL_TREE_TRIGRAMS,
    };
    let (content, bases) = content_keys(stores, *ids.last().unwrap());
    let repo = open_repo(stores);
    common_block_on(async {
        repo.segments().refresh(&**repo.row_meta()).await.unwrap();
        let v1 = repo.segments().family(ds::FAMILY_CHANGESET).clone();
        let v2 = repo.segments().family(ds::FAMILY_CHANGESET_V2).clone();
        let c = repo.segments().family(ds::FAMILY_CONTENT).clone();
        let blobs = repo
            .meta()
            .derived_present("blob-trigrams-v2", &content)
            .await
            .unwrap();
        let trees = repo
            .meta()
            .derived_present("tree-trigrams-v2", &content)
            .await
            .unwrap();
        let search_sealed = content
            .iter()
            .zip(blobs.iter().zip(&trees))
            .all(|(k, (b, t))| {
                (!b || c.holds(k, COL_BLOB_TRIGRAMS)) && (!t || c.holds(k, COL_TREE_TRIGRAMS))
            })
            && bases
                .iter()
                .all(|k| c.holds(k, COL_BLOB_KEYFRAME) || c.holds(k, COL_TREE_KEYFRAME));
        let held = ids
            .iter()
            .enumerate()
            .filter(|(i, id)| {
                v1.holds(&id.0, COL_SKIPLIST)
                    && v1.holds(&id.0, COL_HISTORY_TREE)
                    && v2.holds(&id.0, COL_GENERATION)
                    && v2.holds(&id.0, COL_ROOT_TREE)
                    && (*i + 1 < ids.len() || search_sealed)
            })
            .count();
        let mut rows = 0;
        for kind in ["skiplist", "history-tree-v4"].into_iter().chain(V2_KINDS) {
            rows += repo.row_meta().count_derived(kind).await.unwrap();
        }
        // Search rows of the head's content and keyframes; the parent's own
        // versions are rows retention no longer keeps, never sealed.
        for kind in CONTENT_KINDS {
            let keys = repo
                .row_meta()
                .list_derived_keys(kind, None, 1 << 20)
                .await
                .unwrap();
            rows += keys
                .iter()
                .filter(|k| kind.contains("keyframe") || content.binary_search(k).is_ok())
                .count() as u64;
        }
        (held, rows)
    })
}

/// Every directory of `id`'s tree, sorted.
fn tree_keys(stores: &Stores, id: ChangesetId) -> Vec<Hash> {
    let repo = open_repo(stores);
    common_block_on(async {
        let mut out = Vec::new();
        let mut stack = vec![repo.root_tree(id).await.unwrap()];
        while let Some(t) = stack.pop() {
            out.push(t);
            for e in repo.read_tree(t).await.unwrap().entries.values() {
                if let leep_core::TreeEntry::Dir { tree } = *e {
                    stack.push(tree);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    })
}

/// The directory filters stored, as rows or live `content-v1` values,
/// after checking that each one's subdirectories' filters are stored too.
fn filters_closed(stores: &Stores) -> std::collections::HashSet<Hash> {
    use leep_derive::derived_segments::{self as ds, COL_TREE_TRIGRAMS};
    let repo = open_repo(stores);
    common_block_on(async {
        repo.segments().refresh(&**repo.row_meta()).await.unwrap();
        let mut stored: std::collections::HashSet<Hash> = repo
            .row_meta()
            .list_derived_keys("tree-trigrams-v2", None, 1 << 20)
            .await
            .unwrap()
            .into_iter()
            .collect();
        stored.extend(
            repo.segments()
                .family(ds::FAMILY_CONTENT)
                .keys_with(COL_TREE_TRIGRAMS),
        );
        for t in &stored {
            let Ok(node) = repo.read_tree(*t).await else {
                continue;
            };
            for e in node.entries.values() {
                if let leep_core::TreeEntry::Dir { tree } = *e {
                    assert!(
                        stored.contains(&tree),
                        "the filter of {t} is stored and that of its subdirectory {tree} is not"
                    );
                }
            }
        }
        stored
    })
}

/// A server SIGKILLed at `point` of a derived segments pass in `mode` (a
/// point of family `changeset-v2` after `changeset-v2:`): the store
/// verifies, every value reads as before, and the next server finishes the
/// work. For `merge-stored` the store is first sealed into many small
/// segments in-process, so the server's pass merges them; for the expiry
/// points, with the parent's dead filters too, so the server removes them
/// root first, and a stored filter still means its subtree's are at the
/// kill and after.
fn run_segments_kill(backend: &str, meta_url: Option<String>, mode: &str, point: &str) {
    use leep_derive::derived_segments::{compact_pass, CompactOptions, CompactState, Mode};
    let _g = serial();
    let _w = Watchdog::start();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = match meta_url {
        Some(url) => Stores::with_meta(&root.join("data"), url),
        None => Stores::sqlite(&root.join("data")),
    };
    let made = plant_compactable(&stores);
    let repo = open_repo(&stores);
    common_block_on(leep_derive::derived::derive::<
        leep_derive::derived::HistoryTree,
    >(&repo, *made.last().unwrap()))
    .unwrap();
    // As the server's warmer would, so values do not change under the test.
    common_block_on(leep_derive::derived::derive::<
        leep_derive::derived::LogFilterIndex,
    >(&repo, *made.last().unwrap()))
    .unwrap();
    // The search rows of the head (family content-v1), patched on its
    // parent's: whole rows, patches and keyframes of both kinds.
    common_block_on(repo.derive_search(made[made.len() - 2])).unwrap();
    common_block_on(repo.derive_search(*made.last().unwrap())).unwrap();
    // Directory filter expiry (ADR 0109): the parent's filters, never a
    // head's, are sealed in-process with every row counted live, so the
    // server finds them dead in segments and as rows.
    let expiry = point.contains(":expire-");
    if point.ends_with("merge-stored") || expiry {
        let opts = CompactOptions {
            seal_rows: 1,
            idle_rows: 1,
            max_rows: 8,
            content_max_rows: 8,
            content_keep: if expiry {
                None
            } else {
                CompactOptions::small(Mode::Build).content_keep
            },
            ..CompactOptions::small(Mode::Build)
        };
        let mut st = CompactState::default();
        for _ in 0..if expiry { 8 } else { 1 } {
            common_block_on(compact_pass(&repo, &opts, &mut st, None))
                .unwrap()
                .expect("lease");
        }
    }
    drop(repo);
    let want = segment_values(&stores, &made);
    assert!(want[..2 * made.len()].iter().all(Option::is_some));
    let (_, rows_before) = segment_coverage(&stores, &made);
    let head_dirs = tree_keys(&stores, *made.last().unwrap());
    let dead_dirs: Vec<Hash> = tree_keys(&stores, made[made.len() - 2])
        .into_iter()
        .filter(|t| head_dirs.binary_search(t).is_err())
        .collect();
    if expiry {
        let stored = filters_closed(&stores);
        assert!(dead_dirs.iter().all(|d| stored.contains(d)));
    }
    let tag = format!("{backend}, derived segments {mode} killed at {point}");
    let mut common_args = vec![
        "--derived-segments",
        mode,
        "--debug-derived-segments-small",
        "--debug-derived-segments-first",
        "0s",
        "--derived-segments-interval",
        "1s",
        "--derived-segments-retire-families",
        "all",
    ];
    if expiry {
        common_args.extend([
            "--derived-segments-expire-after",
            "1s",
            "--debug-derived-segments-expire-floor",
            "1",
        ]);
    }
    let mut args = common_args.clone();
    args.extend(["--debug-derived-segments-pause-at", point]);
    let mut server = Server::start_with(0, &stores, root, &args);
    let line = format!("leep-derived-segments: paused at {point}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !server.log_text().contains(&line) {
        assert!(
            Instant::now() < deadline,
            "[{tag}] never paused\n{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let pid = server.pid().unwrap();
    server.kill();
    lapse_leases_of_logged(&tag, &stores, pid);
    let (held, rows) = segment_coverage(&stores, &made);
    progress!("[{tag}] SIGKILLed: {held} changesets sealed, {rows} rows left");
    verify_clean(&format!("{tag}, after SIGKILL"), &stores, &["--full"]);
    assert_eq!(
        segment_values(&stores, &made),
        want,
        "[{tag}] after the kill"
    );
    // A stored filter still means its subtree's are, and the head keeps
    // every filter.
    let stored = filters_closed(&stores);
    assert!(
        head_dirs.iter().all(|d| stored.contains(d)),
        "[{tag}] a filter of the head is gone"
    );
    if mode == "retire" {
        use sqlx::Connection;
        let features: Vec<String> = common_block_on(async {
            if stores.meta.starts_with("sqlite:") {
                let mut c = sqlx::SqliteConnection::connect(&stores.meta).await.unwrap();
                sqlx::query_scalar("SELECT name FROM store_features")
                    .fetch_all(&mut c)
                    .await
                    .unwrap()
            } else {
                let mut c = sqlx::PgConnection::connect(&stores.meta).await.unwrap();
                sqlx::query_scalar("SELECT name FROM store_features")
                    .fetch_all(&mut c)
                    .await
                    .unwrap()
            }
        });
        // Each family records its own feature before its own first delete.
        // The family that goes first rotates each pass, so at a point of
        // one family the other may not have deleted anything yet.
        let (family, feature) = if point.starts_with("changeset-v2:") {
            ("changeset-v2", "derived-segments-2")
        } else if point.starts_with("content-v1:") {
            ("content-v1", "derived-segments-3")
        } else {
            ("changeset-v1", "derived-segments")
        };
        assert!(
            features.iter().any(|f| f == feature),
            "[{tag}] {family} rows were deleted before its feature was recorded: \
             {features:?}"
        );
        // Killed between recording a family's feature and its first delete,
        // nothing need be deleted yet (the other family may not have run).
        if !point.ends_with("feature-recorded") {
            assert!(rows < rows_before, "[{tag}] no row was deleted");
        }
    }
    // The next server finishes the work.
    let server = Server::start_with(0, &stores, root, &common_args);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let (held, rows) = segment_coverage(&stores, &made);
        let expired = !expiry || {
            let stored = filters_closed(&stores);
            dead_dirs.iter().all(|d| !stored.contains(d))
        };
        let done = held == made.len() && (mode != "retire" || rows == 0) && expired;
        if done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "[{tag}] the work was not finished: {held} sealed, {rows} rows\n{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(server);
    verify_clean(
        &format!("{tag}, after the next server"),
        &stores,
        &["--full"],
    );
    assert_eq!(
        segment_values(&stores, &made),
        want,
        "[{tag}] after the next server"
    );
}

/// Kill points of every family: before and after a seal's manifest swap,
/// before a merge's swap, between recording the store feature and the
/// first delete, and after a retirement's delete; and of directory filter
/// expiry, after its row deletes and before its swap (ADR 0109).
const SEGMENT_KILLS: [(&str, &str); 17] = [
    ("build", "seal-stored"),
    ("build", "seal-swapped"),
    ("build", "merge-stored"),
    ("retire", "feature-recorded"),
    ("retire", "retire-deleted"),
    ("build", "changeset-v2:seal-stored"),
    ("build", "changeset-v2:seal-swapped"),
    ("build", "changeset-v2:merge-stored"),
    ("retire", "changeset-v2:feature-recorded"),
    ("retire", "changeset-v2:retire-deleted"),
    ("build", "content-v1:seal-stored"),
    ("build", "content-v1:seal-swapped"),
    ("build", "content-v1:merge-stored"),
    ("retire", "content-v1:feature-recorded"),
    ("retire", "content-v1:retire-deleted"),
    ("retire", "content-v1:expire-rows-deleted"),
    ("retire", "content-v1:expire-stored"),
];

/// The kill points of one group, run in turn. Crash tests still run one at
/// a time (`serial()`); a test per family keeps each short and lets CI's
/// `crash (segment)` shard select them by name.
fn run_segment_kills(backend: &str, group: fn(&str) -> bool) {
    let points: Vec<_> = SEGMENT_KILLS.iter().filter(|(_, p)| group(p)).collect();
    assert!(!points.is_empty());
    for (mode, point) in points {
        if backend == "sqlite" {
            run_segments_kill("sqlite", None, mode, point);
        } else {
            let Some(db) = PgDb::create("leep_e2e") else {
                return;
            };
            run_segments_kill("postgres", Some(db.url.clone()), mode, point);
            drop(db);
        }
    }
}

fn changeset_v1_point(p: &str) -> bool {
    !p.contains(':')
}

fn changeset_v2_point(p: &str) -> bool {
    p.starts_with("changeset-v2:")
}

fn content_point(p: &str) -> bool {
    p.starts_with("content-v1:") && !p.contains(":expire-")
}

fn content_expiry_point(p: &str) -> bool {
    p.starts_with("content-v1:expire-")
}

#[test]
fn every_segment_kill_point_is_in_one_group() {
    let groups: [fn(&str) -> bool; 4] = [
        changeset_v1_point,
        changeset_v2_point,
        content_point,
        content_expiry_point,
    ];
    for (_, p) in SEGMENT_KILLS {
        assert_eq!(groups.iter().filter(|g| g(p)).count(), 1, "{p}");
    }
}

#[test]
fn killed_derived_segment_passes_lose_nothing_sqlite() {
    run_segment_kills("sqlite", changeset_v1_point);
}

#[test]
fn killed_derived_segment_passes_lose_nothing_postgres() {
    run_segment_kills("postgres", changeset_v1_point);
}

#[test]
fn killed_changeset_v2_segment_passes_lose_nothing_sqlite() {
    run_segment_kills("sqlite", changeset_v2_point);
}

#[test]
fn killed_changeset_v2_segment_passes_lose_nothing_postgres() {
    run_segment_kills("postgres", changeset_v2_point);
}

#[test]
fn killed_content_segment_passes_lose_nothing_sqlite() {
    run_segment_kills("sqlite", content_point);
}

#[test]
fn killed_content_segment_passes_lose_nothing_postgres() {
    run_segment_kills("postgres", content_point);
}

#[test]
fn killed_content_segment_expiry_loses_nothing_sqlite() {
    run_segment_kills("sqlite", content_expiry_point);
}

#[test]
fn killed_content_segment_expiry_loses_nothing_postgres() {
    run_segment_kills("postgres", content_expiry_point);
}

// ---------------------------------------------------------------------------
// Several servers coordinating lands (ADR 0056)

/// The lease's TTL the servers run with, and how soon after a leader's
/// SIGKILL every agent must land again.
const LEASE_TTL: Duration = Duration::from_secs(2);

/// The live lease holder of `main`, by advertised address.
fn lease_holder(meta_url: &str) -> Option<String> {
    use sqlx::{Connection, Row};
    common_block_on(async {
        let mut c = sqlx::PgConnection::connect(meta_url).await.ok()?;
        let row = sqlx::query(
            "SELECT address FROM leases WHERE scope = 'land' AND name = 'main' \
             AND expires_at > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT",
        )
        .fetch_optional(&mut c)
        .await
        .ok()??;
        Some(row.get::<String, _>("address"))
    })
}

/// [`lease_holder`], waiting up to `wait` for one: a leader whose queue
/// emptied for a moment can let its lease lapse before the next land
/// takes it again.
fn lease_holder_within(meta_url: &str, wait: Duration) -> Option<String> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(h) = lease_holder(meta_url) {
            return Some(h);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An HTTP agent that lands through server `n % count` and moves on to the
/// next one whenever a request fails, like a client behind a balancer that
/// takes a dead server out. Records when each of its lands was answered.
fn failover_agent(
    n: usize,
    seed: u64,
    addrs: &[SocketAddr],
    shared: &Shared,
    landed_at: &Mutex<Vec<(usize, Instant)>>,
) {
    let who = format!("http-{n}");
    let mut rng = Rng::new(seed ^ ((n as u64 + 1) * 0x9E37));
    let mut k = 0;
    let mut at = n;
    while !shared.stop.load(Ordering::Relaxed) {
        shared.hold();
        let steps: Vec<Step> = (0..1 + rng.below(2))
            .map(|_| {
                k += 1;
                step_for(&who, k, &mut rng)
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut pending = None;
        let way = Way::of(n);
        let landed = loop {
            match http_attempt(addrs[at % addrs.len()], &steps, None, way, &mut pending) {
                Ok(id) => break id,
                Err(why) => {
                    shared.note_retry(&why);
                    assert!(Instant::now() < deadline, "{who} is stuck: {why}");
                    at += 1;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        landed_at.lock().unwrap().push((n, Instant::now()));
        shared
            .confirmed
            .lock()
            .unwrap()
            .push(Confirmed { steps, landed });
    }
}

/// Three servers on one Postgres coordinate the lands of `main`. Each round
/// SIGKILLs whichever server holds the lease; another takes it once it goes
/// stale, and every agent lands again within the lease TTL plus two seconds
/// of the kill. Nothing is lost or landed twice, and the ref moves once per
/// land.
#[test]
fn killed_land_leader_is_replaced_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    let _g = serial();
    let _w = Watchdog::start();
    let seed = env_u64("LEEP_CRASH_SEED", DEFAULT_SEED);
    let rounds = env_u64("LEEP_CRASH_ROUNDS", 3);
    let agents = env_u64("LEEP_CRASH_AGENTS", 6) as usize;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = Stores::with_meta(&root.join("data"), db.url.clone());
    let args = |port: u16| -> Vec<String> {
        vec![
            "--request-timeout".into(),
            REQUEST_TIMEOUT.into(),
            "--land-coordination".into(),
            "on".into(),
            "--advertise-url".into(),
            format!("http://127.0.0.1:{port}"),
            "--peer-url-prefix".into(),
            "http://127.0.0.1:".into(),
        ]
    };
    let start = |port: u16| {
        let a = args(port);
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        Server::start_with(port, &stores, root, &a)
    };
    let mut servers: Vec<Server> = (0..3)
        .map(|_| Server::start_advertised(&stores, root, args))
        .collect();
    let ports: Vec<u16> = servers.iter().map(|s| s.addr.port()).collect();
    let addrs: Vec<SocketAddr> = servers.iter().map(|s| s.addr).collect();
    let shared = Shared::default();
    let landed_at = Mutex::new(Vec::new());
    let mut rng = Rng::new(seed);
    let mut stalls = Vec::new();

    std::thread::scope(|s| {
        let _stop = StopOnDrop(&shared.stop);
        for n in 0..agents {
            let (shared, landed_at, addrs) = (&shared, &landed_at, &addrs);
            s.spawn(move || failover_agent(n, seed, addrs, shared, landed_at));
        }
        for round in 0..rounds {
            let tag = format!("coordinated seed {seed:#x} round {round}");
            std::thread::sleep(Duration::from_millis(800 + rng.below(700) as u64));
            let holder = lease_holder_within(&db.url, 2 * LEASE_TTL)
                .unwrap_or_else(|| panic!("[{tag}] no lease"));
            let i = ports
                .iter()
                .position(|p| holder == format!("http://127.0.0.1:{p}"))
                .unwrap_or_else(|| panic!("[{tag}] lease names {holder}"));
            servers[i].kill();
            let killed = Instant::now();
            progress!("[{tag}] killed the lease holder {holder}");
            // Every agent lands again within the TTL plus two seconds.
            let bound = LEASE_TTL + Duration::from_secs(2);
            std::thread::sleep(bound + Duration::from_millis(200));
            let after = landed_at.lock().unwrap().clone();
            let mut worst = Duration::ZERO;
            for n in 0..agents {
                let first = after
                    .iter()
                    .filter(|(a, t)| *a == n && *t > killed)
                    .map(|(_, t)| t.duration_since(killed))
                    .min()
                    .unwrap_or_else(|| panic!("[{tag}] agent {n} did not land after the kill"));
                assert!(
                    first <= bound,
                    "[{tag}] agent {n} first landed {first:?} after the kill"
                );
                worst = worst.max(first);
            }
            stalls.push(worst);
            let moved = lease_holder(&db.url).unwrap_or_default();
            assert_ne!(moved, holder, "[{tag}] the lease moved on");
            // The first check runs under live traffic. Later ones pause the
            // agents: on a fast runner they landed about four times the
            // store during each check and restart, the trees to read grew
            // with it, and the rounds never converged (CI: a 19 s check,
            // then 424 s, then a final check past the budget).
            if round > 0 {
                shared.pause.store(true, Ordering::Relaxed);
            }
            check_store_live_new(&format!("{tag}, after SIGKILL"), &stores, &shared);
            servers[i] = start(ports[i]);
            shared.pause.store(false, Ordering::Relaxed);
            progress!("[{tag}] restarted it; {} lands so far", after.len());
        }
        std::thread::sleep(Duration::from_millis(400));
        shared.stop.store(true, Ordering::Relaxed);
    });

    let tag = format!("coordinated seed {seed:#x} final");
    progress!("[{tag}] longest wait for a land after each kill: {stalls:?}");
    check_store(&tag, &stores, &shared, false);
    let odd = shared.odd.lock().unwrap();
    assert!(
        odd.is_empty(),
        "[{tag}] unexpected answers: {:?}",
        &odd[..odd.len().min(5)]
    );
    drop(odd);
    let t = Instant::now();
    verify_exact(&tag, &stores, &shared);
    progress!(
        "[{tag}] verify_exact took {:.1}s",
        t.elapsed().as_secs_f64()
    );
    drop(servers);
    drop(db);
}

// ---------------------------------------------------------------------------
// The changeset sweep (ADR 0059 phase 2), SIGKILLed at its three dangerous
// points: a batch announced but not deleted, a batch deleted but not
// settled, and inside the tombstone pass. After each kill `verify --full`
// (stored_parent_missing among its checks) must be clean, every ref must be
// sound, and a rerun collect must finish the job.

/// A commit of one file, straight into the stores.
fn plant_commit(repo: &Repo, parent: Option<ChangesetId>, path: &str, body: &str) -> ChangesetId {
    plant_commit_with(repo, parent, path, body, path)
}

/// [`plant_commit`] with a commit message of its own.
fn plant_commit_with(
    repo: &Repo,
    parent: Option<ChangesetId>,
    path: &str,
    body: &str,
    message: &str,
) -> ChangesetId {
    common_block_on(async {
        let content = repo
            .put_blob(body.as_bytes().to_vec().into())
            .await
            .unwrap();
        repo.create_changeset(Changeset {
            parents: parent.into_iter().collect(),
            author: "crash".into(),
            timestamp: 1,
            message: message.into(),
            changes: BTreeMap::from([(
                RepoPath::new(path).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: body.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    })
}

/// Abandoned stacks off `main`, `n` of them, three deep.
fn plant_garbage(repo: &Repo, round: usize, n: usize) -> Vec<ChangesetId> {
    let head = common_block_on(repo.meta().get_ref("main")).unwrap();
    let mut out = Vec::new();
    for s in 0..n {
        let mut p = head;
        for d in 0..3 {
            let id = plant_commit(
                repo,
                p,
                &format!("g{round}/{s}/{d}"),
                &format!("{round}{s}{d}\n"),
            );
            out.push(id);
            p = Some(id);
        }
    }
    out
}

const SWEEP: &[&str] = &[
    "--unreachable",
    "--fence",
    "0s",
    "--unsafe-no-fence",
    "--changeset-grace",
    "0",
    "--index-fence",
    "0s",
];

/// Start a collect that stops for good at `pause`, wait until it says so,
/// and SIGKILL it there.
fn kill_sweep_at(tag: &str, stores: &Stores, pause: &str) -> u32 {
    use std::io::BufRead;
    let mut child = Command::new(bin("leep-server"))
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs, "gc"])
        .args(SWEEP)
        .args(["--collect-only", "--batch", "4", "--rate", "0"])
        .args(["--debug-pause-at", pause])
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_locked()
        .expect("spawn gc --unreachable");
    let pid = child.id();
    let err = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(err).lines().map_while(|l| l.ok()) {
            if line.contains("leep-sweep: paused at") {
                let _ = tx.send(line);
            }
        }
    });
    let line = rx.recv_timeout(Duration::from_secs(120));
    let _ = child.kill();
    let _ = child.wait();
    let line = line.unwrap_or_else(|_| panic!("[{tag}] collect never reached {pause}"));
    progress!("[{tag}] SIGKILLed gc --unreachable: {line}");
    pid
}

/// [`lapse_leases_of`], saying so in the test's progress.
fn lapse_leases_of_logged(tag: &str, stores: &Stores, pid: u32) {
    let n = lapse_leases_of(stores, pid);
    progress!("[{tag}] let the leases of killed process {pid} lapse ({n} rows)");
}

/// [`gc_ok`] once the gc lease a killed run left has lapsed.
fn gc_after_lease(tag: &str, stores: &Stores, args: &[&str]) -> String {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let out = gc_output(stores, args);
        if out.status.success() {
            return stdout(&out);
        }
        let err = stderr(&out);
        assert!(
            err.contains("another garbage collection is running") && Instant::now() < deadline,
            "[{tag}] gc {args:?} failed\n{}\n{err}",
            stdout(&out)
        );
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// No changeset delete is left announced (`cs-doom-v1` *deleting*).
fn assert_no_delete_announced(tag: &str, repo: &Repo) {
    let rows = common_block_on(repo.meta().list_derived("cs-doom-v1", None, usize::MAX)).unwrap();
    for (k, v) in rows {
        assert_ne!(v.last(), Some(&0), "[{tag}] delete of {k} still announced");
    }
}

fn run_sweep_crash(backend: &str, meta_url: Option<String>) {
    let _g = serial();
    let _w = Watchdog::start();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let stores = match meta_url {
        Some(url) => Stores::with_meta(&root.join("data"), url),
        None => Stores::sqlite(&root.join("data")),
    };
    // Migrate, through a dry run that writes nothing else.
    gc_ok(backend, &stores, &["--dry-run"]);
    let repo = open_repo(&stores);
    let base = plant_commit(&repo, None, "base.txt", "base\n");
    common_block_on(repo.meta().cas_ref("main", None, Some(base))).unwrap();
    // History with rebased lands, kept by the scan window.
    for i in 0..6 {
        let a = plant_commit(&repo, Some(base), &format!("l/{i}"), &format!("{i}\n"));
        common_block_on(repo.land(a, "main")).unwrap();
    }
    for (round, pause) in ["doom:1", "batch:2", "tombstone"].into_iter().enumerate() {
        let tag = format!("{backend}, sweep killed at {pause}");
        let garbage = plant_garbage(&repo, round, 8);
        gc_ok(&tag, &stores, &[SWEEP, &["--condemn-only"]].concat());
        let killed_gc = kill_sweep_at(&tag, &stores, pause);
        verify_clean(&format!("{tag}, after SIGKILL"), &stores, &["--full"]);
        let repo = open_repo(&stores);
        common_block_on(async {
            for name in repo.meta().list_refs().await.unwrap().keys() {
                let head = repo.meta().get_ref(name).await.unwrap().unwrap();
                repo.list_files(head, "").await.unwrap();
            }
        });
        // A rerun finishes: everything planted is gone, nothing announced.
        // The killed run's gc lease lapses first, as for a cron job after
        // a crash.
        lapse_leases_of_logged(&tag, &stores, killed_gc);
        let out = gc_after_lease(&tag, &stores, &[SWEEP, &["--collect-only"]].concat());
        assert!(
            out.contains("collect: fence flag cleared: true"),
            "[{tag}] {out}"
        );
        verify_clean(&format!("{tag}, after the rerun"), &stores, &["--full"]);
        assert_no_delete_announced(&tag, &repo);
        for id in &garbage {
            assert!(
                common_block_on(repo.meta().get_changeset(id))
                    .unwrap()
                    .is_none(),
                "[{tag}] {id} survived the rerun"
            );
        }
    }
    // Nothing reachable went.
    let repo = open_repo(&stores);
    let head = common_block_on(repo.meta().get_ref("main"))
        .unwrap()
        .unwrap();
    for i in 0..6 {
        common_block_on(repo.read_file(head, &RepoPath::new(format!("l/{i}")).unwrap()))
            .unwrap()
            .unwrap_or_else(|| panic!("[{backend}] l/{i} lost"));
    }
}

#[test]
fn killed_changeset_sweep_keeps_ancestry_sqlite() {
    run_sweep_crash("sqlite", None);
}

#[test]
fn killed_changeset_sweep_keeps_ancestry_postgres() {
    let Some(db) = PgDb::create("leep_e2e") else {
        return;
    };
    run_sweep_crash("postgres", Some(db.url.clone()));
    drop(db);
}
