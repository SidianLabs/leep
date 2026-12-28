//! The compactor's passes run beside the runtime's workers, never on them: a
//! stretch of a pass without an await holds up no request, and stopping them
//! ends the pass and lets its lease go. A server that ends stops them before
//! its runtime goes.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, FileChange, FileKind, RepoPath};
use leep_derive::derived::{derive, HistoryTree};
use leep_derive::derived_segments::{compact_pass, CompactOptions, CompactState, Mode, PauseHook};
use leep_derive::Repo;
use leep_server::derived_segments::{spawn, Schedule};

/// Longer than any machine needs, so only a pass on the worker reaches it.
const LONG: Duration = Duration::from_secs(30);

async fn store() -> Repo {
    fill(Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    ))
    .await
}

/// `r` with rows a first pass seals.
async fn fill(r: Repo) -> Repo {
    let mut tip = None;
    for i in 0..12 {
        let body = format!("fn value_{i}() {{}}\n");
        let content = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        let id = r
            .create_changeset(Changeset {
                parents: tip.into_iter().collect(),
                author: "t".into(),
                timestamp: 1,
                message: body.clone(),
                changes: BTreeMap::from([(
                    RepoPath::new("a.rs").unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: body.len() as u64,
                    },
                )]),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        derive::<HistoryTree>(&r, id).await.unwrap();
        tip = Some(id);
    }
    r
}

/// A schedule whose first pass starts at once and pauses at `pause`.
fn schedule(pause: PauseHook) -> Schedule {
    Schedule {
        interval: Duration::from_secs(3600),
        first: Duration::ZERO,
        jitter: Duration::ZERO,
        pass: CompactOptions {
            pause: Some(pause),
            ..CompactOptions::small(Mode::Build)
        },
        feature: None,
        restart: Duration::from_secs(3600),
    }
}

/// On a runtime with one worker, a pass that computes without an await until
/// another task has run gets its answer: that task was not held up.
#[test]
fn a_pass_that_computes_holds_no_worker() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (told, tell) = mpsc::channel();
    let told = Mutex::new(Some(told));
    let hook = PauseHook(Arc::new(move |_| {
        if let Some(told) = told.lock().unwrap().take() {
            let (ran, run) = mpsc::channel();
            tokio::spawn(async move { ran.send(()).unwrap() });
            // The stretch without an await.
            told.send(run.recv_timeout(LONG).is_ok()).unwrap();
        }
        Box::pin(async {})
    }));
    let repo = rt.block_on(store());
    let passes = {
        let _in = rt.enter();
        spawn(repo, schedule(hook)).unwrap()
    };
    let other_task_ran = tell.recv_timeout(2 * LONG).expect("a pass sealed rows");
    assert!(other_task_ran, "the pass held the only worker");
    rt.block_on(passes.stop());
}

/// Once they are stopped the pass is gone, dropped where it waited, and the
/// lease it held is free for the next pass of this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_waits_until_the_pass_is_gone() {
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let repo = store().await;
    let dropped = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(tokio::sync::Notify::new());
    let (d, p) = (dropped.clone(), paused.clone());
    let hook = PauseHook(Arc::new(move |_| {
        let held = Dropped(d.clone());
        let paused = p.clone();
        Box::pin(async move {
            let _held = held;
            paused.notify_one();
            std::future::pending::<()>().await;
        })
    }));
    let passes = spawn(repo.clone(), schedule(hook)).unwrap();
    tokio::time::timeout(LONG, paused.notified()).await.unwrap();
    assert!(!dropped.load(Ordering::SeqCst));
    tokio::time::timeout(LONG, passes.stop()).await.unwrap();
    assert!(dropped.load(Ordering::SeqCst));
    let opts = CompactOptions::small(Mode::Build);
    let next = compact_pass(&repo, &opts, &mut CompactState::default(), None).await;
    let report = next.unwrap().expect("the lease was let go");
    assert!(report.sealed_segments > 0, "{report:?}");
}

/// A pass that panics does not end the passes: they start again after the
/// restart wait, and lands go on meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_that_panics_runs_again_later() {
    let repo = store().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let again = Arc::new(tokio::sync::Notify::new());
    let (c, a) = (calls.clone(), again.clone());
    let hook = PauseHook(Arc::new(move |_| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("a debug panic in a derived segments pass");
        }
        a.notify_one();
        Box::pin(async {})
    }));
    let passes = spawn(
        repo.clone(),
        Schedule {
            restart: Duration::from_millis(300),
            ..schedule(hook)
        },
    )
    .unwrap();
    tokio::time::timeout(LONG, async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first pass reached its hook");
    let content = repo
        .put_blob(Bytes::from_static(b"landed\n"))
        .await
        .unwrap();
    let cs = repo
        .create_changeset(Changeset {
            parents: Vec::new(),
            author: "t".into(),
            timestamp: 1,
            message: "a land while the passes wait".into(),
            changes: BTreeMap::from([(
                RepoPath::new("landed.txt").unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: 7,
                },
            )]),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    tokio::time::timeout(LONG, repo.land(cs, "after-panic"))
        .await
        .expect("a land went on")
        .unwrap();
    tokio::time::timeout(LONG, again.notified())
        .await
        .expect("a pass ran again after the panic");
    tokio::time::timeout(LONG, passes.stop()).await.unwrap();
}

/// A server whose start fails after its pass began stops the pass before
/// it ends: here `--advertise-url` names another process, which is said
/// only once the pass is paused in a stretch of work.
#[cfg(unix)]
#[test]
fn a_start_that_fails_stops_its_pass_first() {
    let dir = tempfile::tempdir().unwrap();
    let meta = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
    let blobs = dir.path().join("blobs");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let meta = leep_meta::SqliteMetaStore::connect(&meta).await.unwrap();
        let blobs = leep_store::FsBlobStore::new(&blobs);
        fill(Repo::new(Arc::new(blobs), Arc::new(meta))).await;
    });
    let log = dir.path().join("server.log");
    let read = {
        let log = log.clone();
        move || std::fs::read_to_string(&log).unwrap_or_default()
    };
    // The advertised address: another process, which answers the server's
    // check of itself only once the pass has paused.
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", other.local_addr().unwrap());
    let paused = "leep-derived-segments: paused at seal-stored";
    std::thread::spawn({
        let read = read.clone();
        move || {
            use std::io::{Read, Write};
            let deadline = Instant::now() + 2 * LONG;
            for c in other.incoming() {
                let Ok(mut c) = c else { continue };
                while !read().contains(paused) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let mut asked = [0u8; 1024];
                let _ = c.read(&mut asked);
                let _ = c.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        }
    });
    let file = std::fs::File::create(&log).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_leep-server"))
        .args(["--listen", "127.0.0.1:0", "--meta", &meta])
        .args(["--blobs", &format!("file://{}", blobs.display())])
        .args(["--derived-segments", "build"])
        .arg("--debug-derived-segments-small")
        .args(["--debug-derived-segments-first", "0s"])
        .args(["--debug-derived-segments-pause-at", "seal-stored"])
        .args(["--land-coordination", "on", "--advertise-url", &url])
        .args(["--peer-url-prefix", "http://127.0.0.1:"])
        .env_remove("RUST_LOG")
        .stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::from(file))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + 4 * LONG;
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = server.kill();
            let _ = server.wait();
            panic!("never ended\n{}", read());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = read();
    assert!(!status.success(), "{status}\n{log}");
    assert!(log.contains(paused), "{log}");
    assert!(log.contains("does not reach this server"), "{log}");
    assert!(!log.contains("panicked"), "{log}");
}

/// A server told to stop while a pass computes waits for the pass and ends
/// cleanly, with and without land coordination, which end in different
/// places. A pass left behind would panic at its first sleep after the
/// runtime closed.
#[cfg(unix)]
#[test]
fn a_server_that_ends_stops_its_pass_first() {
    for coordinated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let meta = format!("sqlite://{}?mode=rwc", dir.path().join("meta.db").display());
        let blobs = dir.path().join("blobs");
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let meta = leep_meta::SqliteMetaStore::connect(&meta).await.unwrap();
            let blobs = leep_store::FsBlobStore::new(&blobs);
            fill(Repo::new(Arc::new(blobs), Arc::new(meta))).await;
        });
        // A server that coordinates has to be told its own address first.
        let port = match coordinated {
            false => 0,
            true => std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port(),
        };
        let url = format!("http://127.0.0.1:{port}");
        let log = dir.path().join("server.log");
        let file = std::fs::File::create(&log).unwrap();
        let mut server = Command::new(env!("CARGO_BIN_EXE_leep-server"));
        server
            .args(["--listen", &format!("127.0.0.1:{port}"), "--meta", &meta])
            .args(["--blobs", &format!("file://{}", blobs.display())])
            .args(["--derived-segments", "build"])
            .arg("--debug-derived-segments-small")
            .args(["--debug-derived-segments-first", "0s"])
            .args(["--debug-derived-segments-pause-at", "seal-stored"])
            .env_remove("RUST_LOG")
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file));
        let mut ready = vec!["leep-derived-segments: paused at seal-stored"];
        if coordinated {
            server
                .args(["--land-coordination", "on", "--advertise-url", &url])
                .args(["--peer-url-prefix", "http://127.0.0.1:"]);
            ready.push("coordinating lands with other servers");
        }
        let mut server = server.spawn().unwrap();
        let read = || std::fs::read_to_string(&log).unwrap();
        // An answer shows that the server runs, and so listens for signals.
        let answers = || {
            use std::io::{Read, Write};
            let log = read();
            let Some((_, at)) = log.split_once("leep-server listening addr=") else {
                return false;
            };
            let mut answer = String::new();
            std::net::TcpStream::connect(at.split_whitespace().next().unwrap_or_default())
                .and_then(|mut c| {
                    c.set_read_timeout(Some(Duration::from_secs(5)))?;
                    c.write_all(b"GET /healthz HTTP/1.0\r\n\r\n")?;
                    c.read_to_string(&mut answer)
                })
                .is_ok_and(|_| answer.starts_with("HTTP/1."))
        };
        let deadline = Instant::now() + 2 * LONG;
        while !(ready.iter().all(|line| read().contains(line)) && answers()) {
            if let Some(status) = server.try_wait().unwrap() {
                panic!("ended with {status} before it was told to\n{}", read());
            }
            if Instant::now() > deadline {
                let _ = server.kill();
                let _ = server.wait();
                panic!("the pass never paused\n{}", read());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let told = Command::new("kill")
            .args(["-TERM", &server.id().to_string()])
            .status();
        assert!(told.unwrap().success());
        let deadline = Instant::now() + 2 * LONG;
        let status = loop {
            if let Some(status) = server.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = server.kill();
                let _ = server.wait();
                panic!("coordinated {coordinated}: never ended\n{}", read());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let log = read();
        assert!(
            status.success(),
            "coordinated {coordinated}: {status}\n{log}"
        );
        assert!(
            !log.contains("panicked"),
            "coordinated {coordinated}:\n{log}"
        );
    }
}
