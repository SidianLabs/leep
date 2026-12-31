//! `leep-server repack` with the real binaries (ADR 0029): a history is
//! packed while a server serves it, and everything a user can ask answers
//! the same before and after; `verify --full --rehash` is clean; a repack
//! killed with SIGKILL at several points loses nothing; a packed store
//! backs up and restores; and a server killed while its background merges
//! wait for their fence never merges their packs again (ADR 0080). Run
//! `cargo build --workspace` first.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use serde_json::Value;

/// Server request timeout, and a repack fence comfortably above it.
const REQUEST_TIMEOUT: &str = "2s";
const FENCE: &str = "3s";

fn repack(stores: &Stores, extra: &[&str]) -> Value {
    let mut args = vec!["repack", "--fence", FENCE, "--json"];
    args.extend_from_slice(extra);
    let out = server_cmd(stores, &args);
    assert_ok(&out, "leep-server repack");
    serde_json::from_str(&stdout(&out)).unwrap_or_else(|e| panic!("{e}: {}", stdout(&out)))
}

fn verify_clean(stores: &Stores, what: &str) {
    let out = server_cmd(stores, &["verify", "--full", "--rehash", "--json"]);
    let v: Value = serde_json::from_str(&stdout(&out))
        .unwrap_or_else(|e| panic!("{what}: {e}\n{}\n{}", stdout(&out), stderr(&out)));
    assert_eq!(out.status.code(), Some(0), "{what}: {v}");
    assert_eq!(v["ok"], true, "{what}: {v}");
    assert!(v["stats"]["blobs_rehashed"].as_u64().unwrap() > 0, "{what}");
}

fn blobs_dir(stores: &Stores) -> std::path::PathBuf {
    stores.blobs.strip_prefix("file://").unwrap().into()
}

/// Loose objects a repack packs: files named by their hash in a shard
/// directory, segment blobs left out (they stay loose, ADR 0108).
fn loose(stores: &Stores) -> usize {
    loose_split(stores).0
}

/// Loose segment blobs, which a repack leaves loose (ADR 0108).
fn loose_segments(stores: &Stores) -> usize {
    loose_split(stores).1
}

fn loose_split(stores: &Stores) -> (usize, usize) {
    let prefixes = leep_derive::segment_blob_prefixes();
    let (mut plain, mut segments) = (0, 0);
    for shard in fs::read_dir(blobs_dir(stores)).unwrap().flatten() {
        if shard.file_name().len() == 2 {
            for f in fs::read_dir(shard.path()).unwrap().flatten() {
                if f.file_name().len() != 62 {
                    continue;
                }
                let b = fs::read(f.path()).unwrap();
                if prefixes.iter().any(|p| b.starts_with(p)) {
                    segments += 1;
                } else {
                    plain += 1;
                }
            }
        }
    }
    (plain, segments)
}

fn pack_files(stores: &Stores) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(blobs_dir(stores).join("packs"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".pack") || n.ends_with(".idx"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

const BODY: &str = "fn body() {\n    let needle = 1;\n}\n";

/// A history with many versions of the same files, so packing has deltas
/// to find, plus a branch, a tag and an unlanded changeset.
fn populate(client: &Client, root: &Path) -> std::path::PathBuf {
    let wc = root.join("wc");
    client.ok(root, &["init", wc.to_str().unwrap()]);
    write(&wc, "src/lib.rs", BODY);
    write(&wc, "docs/README.md", "# demo\n");
    write(&wc, "data/table.txt", "row 0\n");
    client.ok(&wc, &["commit", "-m", "seed"]);
    client.ok(&wc, &["land"]);
    let mut table = String::from("row 0\n");
    for i in 1..25 {
        table.push_str(&format!("row {i}: some values that repeat {i} {i} {i}\n"));
        write(&wc, "data/table.txt", &table);
        write(
            &wc,
            "src/lib.rs",
            &format!("{BODY}// revision {i}\nfn f{i}() {{ needle(); }}\n"),
        );
        if i % 5 == 0 {
            write(&wc, &format!("docs/note{i}.md"), &format!("note {i}\n"));
        }
        client.ok(&wc, &["commit", "-m", &format!("step {i}")]);
        client.ok(&wc, &["land"]);
    }
    client.ok(&wc, &["tag", "v1"]);
    client.ok(&wc, &["branch", "release"]);
    write(&wc, "src/lib.rs", "unlanded\n");
    client.ok(&wc, &["commit", "-m", "unlanded work"]);
    wc
}

/// What a user can ask about `main`.
fn answers(client: &Client, wc: &Path) -> Value {
    let search = |args: &[&str]| {
        let mut v = client.json(wc, args);
        if let Some(stats) = v["stats"].as_object_mut() {
            stats.remove("blob_rows_derived");
            stats.remove("tree_rows_derived");
        }
        v
    };
    serde_json::json!({
        "log": client.json(wc, &["log", "main", "-n", "1000"]),
        "log_path": client.json(wc, &["log", "main", "--path", "data", "-n", "100"]),
        "blame": client.json(wc, &["blame", "main", "data/table.txt"]),
        "blame_lib": client.json(wc, &["blame", "v1", "src/lib.rs"]),
        "search": search(&["search", "needle", "--rev", "main"]),
        "show": client.ok(wc, &["show", "main"]),
        "show_tag": client.ok(wc, &["show", "v1"]),
    })
}

/// A fresh working copy's files, as a checkout reads every blob of a tree.
fn checkout(client: &Client, root: &Path, name: &str) -> Vec<(String, String)> {
    let wc = root.join(name);
    client.ok(root, &["init", wc.to_str().unwrap()]);
    client.ok(&wc, &["sync"]);
    let mut out = Vec::new();
    let mut stack = vec![wc.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((
                    p.strip_prefix(&wc).unwrap().display().to_string(),
                    fs::read_to_string(&p).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn repack_beside_a_server_changes_no_answer() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let stores = Stores::sqlite(&work.join("site"));
    let server = Server::start_with(0, &stores, work, &["--request-timeout", REQUEST_TIMEOUT]);
    let client = Client::new(&server.url, &work.join("cache"));
    let wc = populate(&client, work);
    let before = answers(&client, &wc);
    let files = checkout(&client, work, "co-before");
    let loose_before = loose(&stores);
    assert!(loose_before > 50, "{loose_before}");

    // The server keeps running and serving through the repack.
    let r = repack(&stores, &[]);
    assert_eq!(r["loose_before"].as_u64().unwrap(), loose_before as u64);
    assert_eq!(r["objects"].as_u64().unwrap(), loose_before as u64, "{r}");
    assert!(
        r["deltas"].as_u64().unwrap() > 20,
        "versions are deltas: {r}"
    );
    assert!(
        r["pack_bytes"].as_u64().unwrap() < r["logical_bytes"].as_u64().unwrap() / 2,
        "{r}"
    );
    assert_eq!(
        r["loose_after"].as_u64().unwrap(),
        loose_segments(&stores) as u64,
        "{r}"
    );
    assert_eq!(loose(&stores), 0);
    assert_eq!(pack_files(&stores).len(), 2);
    assert_eq!(
        answers(&client, &wc),
        before,
        "same server, after the repack"
    );
    assert_eq!(checkout(&client, work, "co-live"), files);
    verify_clean(&stores, "after the first repack");

    // New work lands loose beside the pack. The default (incremental)
    // repack walks only the new changesets (the landed one, and the working
    // copy's commit it was landed from, whose tree is not stored and which
    // the walk goes through) and packs only their objects into a second
    // pack, leaving the first alone.
    write(&wc, "src/lib.rs", &format!("{BODY}// after the repack\n"));
    client.ok(&wc, &["commit", "-m", "after repack"]);
    client.ok(&wc, &["land"]);
    let after_work = answers(&client, &wc);
    let new_loose = loose(&stores) as u64;
    assert!(new_loose > 0);
    let first_pack = pack_files(&stores);
    let r2 = repack(&stores, &[]);
    assert_eq!(r2["mode"], "incremental", "{r2}");
    assert_eq!(r2["changesets"], 2, "{r2}");
    assert_eq!(r2["walk_truncated"], false, "{r2}");
    assert_eq!(r2["objects"].as_u64().unwrap(), new_loose, "{r2}");
    assert_eq!(
        (r2["packs_merged"].as_u64(), r2["packs_after"].as_u64()),
        (Some(0), Some(2)),
        "{r2}"
    );
    assert_eq!(loose(&stores), 0);
    assert_eq!(pack_files(&stores).len(), 4);
    assert!(first_pack.iter().all(|f| pack_files(&stores).contains(f)));
    assert_eq!(answers(&client, &wc), after_work);
    verify_clean(&stores, "after the incremental repack");

    // A full repack folds both into one new pack and deletes the old ones.
    let r3 = repack(&stores, &["--full"]);
    assert_eq!(r3["mode"], "full", "{r3}");
    assert_eq!(r3["packs_before"], 2, "{r3}");
    assert_eq!(r3["old_packs_removed"], 2, "{r3}");
    assert!(r3["frames_reused"].as_u64().unwrap() > 0, "{r3}");
    assert_eq!(pack_files(&stores).len(), 2);
    assert_eq!(answers(&client, &wc), after_work);
    drop(server);

    // A fresh server over the packed store, with nothing cached.
    let server = Server::start(&stores, work);
    let client = Client::new(&server.url, &work.join("cache2"));
    assert_eq!(answers(&client, &wc), after_work, "restarted server");
    verify_clean(&stores, "after the second repack");
    drop(server);

    // Blob stores with nowhere to keep packs are refused, clearly.
    let out = server_cmd(
        &Stores {
            meta: stores.meta.clone(),
            blobs: "mem://".into(),
        },
        &["repack"],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("is neither"), "{}", stderr(&out));
    let out = server_cmd(&stores, &["repack", "--fence", "0"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("--unsafe-no-fence"),
        "{}",
        stderr(&out)
    );
    let out = server_cmd(&stores, &["repack", "--full", "--geometric", "3"]);
    assert!(!out.status.success(), "--full takes no merge rule");
}

/// SIGKILL `repack` at several moments: while it walks and writes, just
/// after it publishes, and during its cleanup. Every answer stays the same
/// and the next repack finishes the job.
#[test]
fn killed_repack_loses_nothing() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let stores = Stores::sqlite(&work.join("site"));
    let server = Server::start(&stores, work);
    let client = Client::new(&server.url, &work.join("cache"));
    let wc = populate(&client, work);
    let before = answers(&client, &wc);
    drop(server);

    let spawn = |fence: &str| {
        Command::new(bin("leep-server"))
            .args(["--meta", &stores.meta, "--blobs", &stores.blobs])
            .args(["repack", "--fence", fence, "--unsafe-no-fence"])
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_locked()
            .unwrap()
    };
    let published = || pack_files(&stores).iter().any(|f| f.ends_with(".idx"));
    // Early kills (by time), a kill right after publish (during the fence),
    // and kills during cleanup with no fence.
    let plans: [(&str, Option<Duration>); 5] = [
        ("10m", Some(Duration::from_millis(30))),
        ("10m", Some(Duration::from_millis(150))),
        ("10m", None),
        ("0", Some(Duration::from_millis(5))),
        ("0", Some(Duration::from_millis(60))),
    ];
    for (i, (fence, after)) in plans.into_iter().enumerate() {
        let mut child = spawn(fence);
        match after {
            Some(d) => std::thread::sleep(d),
            None => {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !published() {
                    assert!(Instant::now() < deadline, "repack never published");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        let server = Server::start(&stores, work);
        let client = Client::new(&server.url, &work.join(format!("cache-k{i}")));
        assert_eq!(answers(&client, &wc), before, "after kill {i}");
        drop(server);
        verify_clean(&stores, &format!("after kill {i}"));
    }
    // Full, so every pack a killed run published folds into one: an
    // incremental run keeps packs that already grow geometrically, and how
    // many the kills left depends on timing.
    let r = repack(&stores, &["--full", "--unsafe-no-fence"]);
    assert_eq!(
        r["loose_after"].as_u64().unwrap(),
        loose_segments(&stores) as u64,
        "{r}"
    );
    assert_eq!(pack_files(&stores).len(), 2, "{:?}", pack_files(&stores));
    let leftovers: Vec<_> = fs::read_dir(blobs_dir(&stores).join("packs"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let server = Server::start(&stores, work);
    let client = Client::new(&server.url, &work.join("cache-final"));
    assert_eq!(answers(&client, &wc), before);
    verify_clean(&stores, "after the final repack");
}

/// A packed store backs up (its packs are copied as files, ADR 0039) and
/// restores into fresh stores that answer the same.
#[test]
fn packed_store_backs_up_and_restores() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let src = Stores::sqlite(&work.join("src"));
    let server = Server::start(&src, work);
    let client = Client::new(&server.url, &work.join("cache"));
    let wc = populate(&client, work);
    drop(server);
    repack(&src, &["--unsafe-no-fence"]);
    assert_eq!(loose(&src), 0);
    let server = Server::start(&src, work);
    let client = Client::new(&server.url, &work.join("cache-src"));
    let before = answers(&client, &wc);
    drop(server);

    let out_dir = work.join("backup");
    let out = server_cmd(
        &src,
        &[
            "backup",
            "--out",
            out_dir.to_str().unwrap(),
            "--rehash",
            "--json",
        ],
    );
    assert_ok(&out, "backup of a packed store");
    let b: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(b["ok"], true, "{b}");
    // The pack crossed as files; no object went one by one.
    assert_eq!(b["manifest"]["blobs"]["packs_copied"], 1, "{b}");
    assert_eq!(b["manifest"]["blobs"]["copied"], 0, "{b}");
    let pool = out_dir.join("blobs").join("packs");
    for f in pack_files(&src) {
        assert_eq!(
            fs::read(pool.join(&f)).unwrap(),
            fs::read(blobs_dir(&src).join("packs").join(&f)).unwrap(),
            "{f}"
        );
    }
    let name = b["manifest"]["name"].as_str().unwrap().to_string();
    // An unchanged packed store has nothing new to copy: listings agree on
    // logical sizes.
    let again = server_cmd(
        &src,
        &[
            "backup",
            "--out",
            out_dir.to_str().unwrap(),
            "--name",
            "again",
            "--json",
        ],
    );
    assert_ok(&again, "second backup");
    let again: Value = serde_json::from_str(&stdout(&again)).unwrap();
    assert_eq!(again["manifest"]["blobs"]["copied"], 0, "{again}");
    assert_eq!(again["manifest"]["blobs"]["replaced"], 0, "{again}");
    assert_eq!(again["manifest"]["blobs"]["packs_copied"], 0, "{again}");
    let out = server_cmd(
        &src,
        &[
            "backup-verify",
            "--from",
            out_dir.to_str().unwrap(),
            "--rehash",
        ],
    );
    assert_ok(&out, "backup-verify --rehash of a pool holding packs");

    let dest = Stores::sqlite(&work.join("dest"));
    let out = server_cmd(
        &dest,
        &[
            "restore",
            "--from",
            out_dir.to_str().unwrap(),
            "--snapshot",
            &name,
            "--rehash",
            "--json",
        ],
    );
    assert_ok(&out, "restore");
    assert_eq!(
        pack_files(&dest),
        pack_files(&src),
        "the packs restore as files"
    );
    assert_eq!(loose(&dest), 0);
    verify_clean(&dest, "restored");
    let server = Server::start(&dest, work);
    let client = Client::new(&server.url, &work.join("cache-dest"));
    assert_eq!(answers(&client, &wc), before, "restored answers");
    drop(server);
    // The restored store packs too.
    repack(&dest, &["--unsafe-no-fence"]);
    verify_clean(&dest, "restored and repacked");
}

/// Copies of each object across the published packs, leaving out the
/// retired ones if `searched`.
fn pack_copies(stores: &Stores, searched: bool) -> std::collections::BTreeMap<String, usize> {
    let dir = blobs_dir(stores).join("packs");
    let retired = retired_ids(stores);
    let mut out = std::collections::BTreeMap::new();
    for f in pack_files(stores) {
        let Some(id) = f.strip_suffix(".idx") else {
            continue;
        };
        if searched && retired.iter().any(|r| r == id) {
            continue;
        }
        let idx = leep_store::pack::PackIndex::decode(fs::read(dir.join(&f)).unwrap()).unwrap();
        for r in 0..idx.len() {
            *out.entry(idx.hash_at(r).to_hex()).or_default() += 1;
        }
    }
    out
}

/// The ids `packs/retired` names.
fn retired_ids(stores: &Stores) -> Vec<String> {
    fs::read_to_string(blobs_dir(stores).join("packs/retired"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(id, _)| id.to_string()))
        .collect()
}

/// Every entry of `dir` with its size: a merge in progress changes it
/// (temp files, a new pack, the retired record).
fn dir_state(dir: &Path) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let len = e.metadata().ok()?.len();
                    Some((e.file_name().to_string_lossy().into_owned(), len))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.metadata().unwrap().len()).sum())
        .unwrap_or(0)
}

/// A server SIGKILLed while its background merges wait for their fence,
/// several times: the merged packs stay retired across restarts, so they
/// are never searched or merged again, and a server started after the
/// fence deletes them. Before ADR 0080 each restart merged them again,
/// and the pack directory grew with every restart.
#[test]
fn background_merges_killed_inside_the_fence_do_not_grow_the_pack_dir() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let stores = Stores::sqlite(&work.join("site"));
    // A merge every interval. The fence is long enough that every kill below
    // is inside it, which the test asserts; the last server's is short, so
    // that it sweeps.
    const INTERVAL: Duration = Duration::from_secs(1);
    const FENCE: Duration = Duration::from_secs(3600);
    // How many intervals the packs directory stays unchanged before a kill.
    const QUIET_INTERVALS: u32 = 3;
    let start = |port: u16, fence: Duration| {
        let (interval, fence) = (
            format!("{}s", INTERVAL.as_secs()),
            format!("{}s", fence.as_secs()),
        );
        let flags = [
            "--land-pack-min-objects",
            "1",
            "--background-repack-packs",
            "2",
            "--background-repack-interval",
            &interval,
            "--background-repack-fence",
            &fence,
        ];
        Server::start_with(port, &stores, work, &flags)
    };
    // Before anything is merged, so before any pack is retired.
    let began = Instant::now();
    let mut server = start(0, FENCE);
    // Restarts bind the same address again: the client keeps its URL.
    let port = server.addr.port();
    let client = Client::new(&server.url, &work.join("cache"));
    let wc = work.join("wc");
    client.ok(work, &["init", wc.to_str().unwrap()]);
    let packs_dir = blobs_dir(&stores).join("packs");
    let mut sizes = Vec::new();
    for round in 0..4 {
        let retired_before = retired_ids(&stores).len();
        for i in 0..8 {
            write(
                &wc,
                &format!("src/r{round}/f{i}.txt"),
                &format!("round {round} file {i}\n"),
            );
            client.ok(&wc, &["commit", "-m", &format!("round {round} change {i}")]);
            client.ok(&wc, &["land"]);
        }
        // Wait for a background merge to retire packs, then for the merges
        // to settle, and kill the server inside the fence.
        let deadline = Instant::now() + Duration::from_secs(60);
        while retired_ids(&stores).len() <= retired_before {
            assert!(
                Instant::now() < deadline,
                "round {round}: no merge; packs {:?}\n{}",
                pack_files(&stores),
                server.log_text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // A merge changes the directory when it starts (a temp file), at its
        // index rename and at its retire append. A kill between the last
        // two leaves the packs it replaced unretired until the next merge,
        // a window ADR 0080 accepts, and the store test
        // `a_merge_stopped_anywhere_after_publishing_leaves_one_copy_after_a_restart`
        // kills merges in it. After a quiet spell a kill inside it is
        // unlikely, not impossible: a merge that stalls longer than the spell
        // between the two (a slow directory fsync on a loaded machine) is
        // still hit. So if "searched twice" fails here, either that happened,
        // and the duplicates are one published pack's objects and the packs
        // it replaced, or a retirement was lost across a restart, the bug
        // this test is for.
        let quiet = INTERVAL * QUIET_INTERVALS;
        let deadline = Instant::now() + Duration::from_secs(60);
        let (mut state, mut since) = (dir_state(&packs_dir), Instant::now());
        while since.elapsed() < quiet {
            assert!(
                Instant::now() < deadline,
                "round {round}: merges never settled; packs {:?}\n{}",
                pack_files(&stores),
                server.log_text()
            );
            std::thread::sleep(Duration::from_millis(100));
            let now = dir_state(&packs_dir);
            if now != state {
                (state, since) = (now, Instant::now());
            }
        }
        assert!(
            began.elapsed() < FENCE,
            "round {round}: past the fence of the packs retired so far"
        );
        server.kill();
        let dup: Vec<_> = pack_copies(&stores, true)
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .collect();
        assert!(dup.is_empty(), "round {round}: searched twice: {dup:?}");
        sizes.push(dir_bytes(&packs_dir));
        server = start(port, FENCE);
    }
    let log = client.json(&wc, &["log", "main", "-n", "1000"]);
    let files = checkout(&client, work, "co-before");
    assert_eq!(files.len(), 32);
    server.kill();

    // After the fence a new server deletes every retired pack.
    std::thread::sleep(Duration::from_secs(3));
    let server = start(port, Duration::from_secs(1));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !retired_ids(&stores).is_empty() {
        assert!(
            Instant::now() < deadline,
            "not swept\n{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let copies = pack_copies(&stores, false);
    assert!(
        copies.values().all(|&n| n == 1),
        "one copy of each object: {copies:?}"
    );
    let junk: Vec<String> = fs::read_dir(&packs_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".tmp-"))
        .collect();
    assert!(junk.is_empty(), "{junk:?}");
    let packs: Vec<String> = pack_files(&stores);
    let pack_count = packs.iter().filter(|f| f.ends_with(".pack")).count();
    assert_eq!(
        pack_count * 2,
        packs.len(),
        "every pack has its index: {packs:?}"
    );
    let swept = dir_bytes(&packs_dir);
    assert!(
        swept <= *sizes.iter().max().unwrap(),
        "{swept} bytes after the sweep, {sizes:?} before"
    );
    assert_eq!(client.json(&wc, &["log", "main", "-n", "1000"]), log);
    assert_eq!(checkout(&client, work, "co-after"), files);
    drop(server);
    verify_clean(&stores, "after restarts and the sweep");
}
