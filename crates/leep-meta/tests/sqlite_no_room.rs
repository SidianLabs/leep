//! A SQLite store whose files may not grow any more, as on a full disk or a
//! failing one: SQLite's writes, first those of its checkpoints and then those
//! of its commits, end in I/O errors until there is room again.
#![cfg(target_os = "linux")]

use std::sync::Arc;

use bytes::Bytes;
use leep_core::{Changeset, ChangesetId, Hash, MetaStore, RefUpdateContext};
use leep_meta::SqliteMetaStore;
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

const CHILD: &str = "LEEP_TEST_NO_ROOM";

/// The limit is the process's, so the store lives in one of its own, where
/// the signal that comes with the error is ignored.
#[test]
fn a_store_without_room_loses_no_answered_write() {
    let me = std::env::current_exe().unwrap();
    let out = std::process::Command::new("sh")
        .args([
            "-c",
            "trap '' XFSZ; exec \"$0\" --exact in_a_process_of_its_own --nocapture",
        ])
        .arg(me)
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}{err}");
    assert!(said.contains("no room, then room"), "{said}{err}");
}

fn limit(bytes: Option<u64>) {
    let maximum = getrlimit(Resource::Fsize).maximum;
    let current = bytes.or(maximum);
    setrlimit(Resource::Fsize, Rlimit { current, maximum }).unwrap();
}

/// Puts in turn and at once, most of which share their commits, and moves of
/// a ref, some of which lose; which rows and which head were answered.
struct Writes {
    s: Arc<SqliteMetaStore>,
    ids: Vec<ChangesetId>,
    at: usize,
    stored: Vec<Hash>,
    refused: Vec<Hash>,
    errors: usize,
}

impl Writes {
    async fn round(&mut self, n: u32) {
        let puts: Vec<_> = (0..8u32)
            .map(|i| {
                let (s, key) = (
                    self.s.clone(),
                    Hash::of_blob(&[n, i].map(u32::to_be_bytes).concat()),
                );
                tokio::spawn(async move {
                    let value = Bytes::from(vec![i as u8; 20_000]);
                    (key, s.put_derived("x-v1", &key, value).await)
                })
            })
            .collect();
        for put in puts {
            match put.await.unwrap() {
                (key, Ok(())) => self.stored.push(key),
                (key, Err(_)) => self.refused.push(key),
            }
        }
        let ctx = RefUpdateContext::new("land");
        let (here, next) = (self.ids[self.at], self.ids[self.at + 1]);
        let elsewhere = self.ids[199];
        for from in [elsewhere, here] {
            let done = self.s.cas_ref_logged("main", Some(from), Some(next), &ctx);
            match done.await {
                Ok(true) => self.at += 1,
                Ok(false) => assert_eq!(from, elsewhere),
                Err(_) => self.errors += 1,
            }
        }
    }

    /// What another process finds, now or after this one is killed.
    async fn check(&self, url: &str, when: &str) {
        let other = SqliteMetaStore::connect(url).await.unwrap();
        let head = other.get_ref("main").await.unwrap();
        assert_eq!(head, Some(self.ids[self.at]), "{when}: an answered move");
        for key in &self.stored {
            let row = other.get_derived("x-v1", key).await.unwrap();
            assert!(row.is_some(), "{when}: an answered write is lost");
        }
        for key in &self.refused {
            let row = other.get_derived("x-v1", key).await.unwrap();
            assert!(row.is_none(), "{when}: a refused write is stored");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_a_process_of_its_own() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("meta.db");
    let url = format!("sqlite://{}?mode=rwc", file.display());
    let s = Arc::new(SqliteMetaStore::connect(&url).await.unwrap());
    let mut ids = Vec::new();
    for n in 0..200 {
        let cs = Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: n,
            message: String::new(),
            changes: Default::default(),
            extra: Default::default(),
        };
        ids.push(s.put_changeset(&cs).await.unwrap());
    }
    let ctx = RefUpdateContext::new("land");
    assert!(s
        .cas_ref_logged("main", None, Some(ids[0]), &ctx)
        .await
        .unwrap());
    let (stored, refused) = (Vec::new(), Vec::new());
    let mut w = Writes {
        s,
        ids,
        at: 0,
        stored,
        refused,
        errors: 0,
    };

    // The log is copied into the file every 4 MB, which this file cannot
    // take twice: a while later writes fail too.
    limit(Some(6 << 20));
    for n in 0..80 {
        w.round(n).await;
    }
    let size = std::fs::metadata(&file).unwrap().len();
    assert!(size <= 6 << 20, "{size}");
    assert!(w.stored.len() > 100 && w.at > 10, "some had room");
    assert!(w.refused.len() > 100 && w.errors > 10, "some had none");

    limit(None);
    let (before, errors) = (w.refused.len(), w.errors);
    for n in 80..100 {
        w.round(n).await;
    }
    assert_eq!((w.refused.len(), w.errors), (before, errors), "room again");
    w.check(&url, "with the store open").await;

    let copy = tempfile::tempdir().unwrap();
    for f in ["meta.db", "meta.db-wal"] {
        std::fs::copy(dir.path().join(f), copy.path().join(f)).unwrap();
    }
    let killed = format!("sqlite://{}", copy.path().join("meta.db").display());
    w.check(&killed, "after a kill").await;
    println!(
        "no room, then room: {} stored, {before} refused",
        w.stored.len()
    );
}
