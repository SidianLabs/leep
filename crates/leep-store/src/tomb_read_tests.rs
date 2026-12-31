//! Reading only the new lines of `packs/tombstones` (issue 162): views that
//! read on from where they stopped hold what a whole read holds, whatever
//! the writers did meanwhile.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;

use bytes::Bytes;
use leep_core::{BlobStore, Hash};

use crate::packset::{
    append_tombstones, parse_tombstones, published_ids, tombstone_line, DeadSet, PackSet,
    PACKS_DIR, TOMBSTONES,
};
use crate::FsBlobStore;

/// A batch large enough to be written as one pack.
fn batch(tag: &str) -> Vec<(Hash, Bytes)> {
    (0..24)
        .map(|i| {
            let data = Bytes::from(format!("{tag} object {i} "));
            (Hash::of_blob(&data), data)
        })
        .collect()
}

/// A small deterministic generator, so a failing seed can be run again.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

/// Each pack of `set`'s view with its dead hashes, refreshed first.
fn dead_of(set: &PackSet) -> BTreeMap<String, HashSet<Hash>> {
    let v = set.refresh().unwrap();
    v.packs
        .iter()
        .map(|(p, dead)| (p.id.clone(), dead.to_set()))
        .collect()
}

/// What a whole read by a new reader finds.
fn whole(root: &Path) -> BTreeMap<String, HashSet<Hash>> {
    dead_of(&PackSet::new(root, 1 << 20))
}

/// Replace the tombstones file with `lines` by a rename, as a rewrite does.
fn rename_in(dir: &Path, lines: &[(String, Hash)]) {
    let body: String = lines.iter().map(|(p, h)| tombstone_line(p, h)).collect();
    let tmp = dir.join(".tombstones.test");
    std::fs::write(&tmp, body).unwrap();
    std::fs::rename(&tmp, dir.join(TOMBSTONES)).unwrap();
}

/// Off Unix a file's stamp is its length and modification time, with no
/// inode, as on main. A rewrite that drops a line and an append of one
/// between two refreshes of a reader leave the length as it was, and on a
/// clock that ticks coarsely (about 15 ms on Windows) the time too, so the
/// reader takes the file as unchanged until it changes again. Nothing reads
/// on there, so that is all a reader is not promised off Unix. The test
/// gives each file it changed a time later than any before, so the rest
/// still runs there.
#[cfg(not(unix))]
fn later_time(path: &Path, last: &mut Option<std::time::SystemTime>) {
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let t = last.map_or(now, |l| now.max(l + std::time::Duration::from_secs(1)));
    f.set_modified(t).unwrap();
    *last = Some(t);
}

/// On Unix the inode and the read on from the end tell the changes apart.
#[cfg(unix)]
fn later_time(_: &Path, _: &mut Option<std::time::SystemTime>) {}

fn lines_of(dir: &Path) -> Vec<(String, Hash)> {
    let text = std::fs::read(dir.join(TOMBSTONES)).unwrap_or_default();
    let mut out: Vec<(String, Hash)> = parse_tombstones(&text)
        .into_iter()
        .flat_map(|(p, hs)| hs.into_iter().map(move |h| (p.clone(), h)))
        .collect();
    out.sort();
    out
}

/// Generated sequences of what writers do to the file (appends, torn
/// appends and the cut of them, rewrites that drop or add lines, removal,
/// a cut below what was read, new packs), read by two readers on one
/// directory: after each step, each reader that refreshes holds what a
/// whole read holds.
#[tokio::test]
async fn reading_on_holds_what_a_whole_read_holds() {
    let seeds: u64 = std::env::var("LEEP_TOMB_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let only: Option<u64> = std::env::var("LEEP_TOMB_SEED")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in only.map_or(0..seeds, |s| s..s + 1) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(PACKS_DIR);
        let store = FsBlobStore::new(root);
        let mut hashes: Vec<Hash> = Vec::new();
        for i in 0..3 {
            let items = batch(&format!("seed {seed} pack {i}"));
            hashes.extend(items.iter().map(|(h, _)| *h));
            store.put_many(items).await.unwrap();
        }
        let readers = [PackSet::new(root, 1 << 20), PackSet::new(root, 1 << 20)];
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut packs_made = 3;
        // Packs whose index is set aside: unlisted, as if deleted, until it
        // is put back, as if the same pack were published again. Lines
        // naming them meanwhile come before readers list them again.
        let mut hidden: Vec<String> = Vec::new();
        let mut last_time = None;
        let idx = |id: &str| dir.join(format!("{id}.idx"));
        let aside = |id: &str| dir.join(format!("{id}.idx-aside"));
        for step in 0..80 {
            let ids = published_ids(&dir).unwrap();
            let line = |rng: &mut Rng| {
                // Now and then a pack that does not exist (deleted), or one
                // set aside.
                let id = if rng.chance(10) {
                    "f".repeat(64)
                } else if !hidden.is_empty() && rng.chance(30) {
                    hidden[rng.below(hidden.len() as u64) as usize].clone()
                } else {
                    ids[rng.below(ids.len() as u64) as usize].clone()
                };
                let h = hashes[rng.below(hashes.len() as u64) as usize];
                (id, h)
            };
            let what = rng.below(100);
            let did = match what {
                0..=44 => {
                    let n = 1 + rng.below(4);
                    let body: String = (0..n)
                        .map(|_| {
                            let (p, h) = line(&mut rng);
                            tombstone_line(&p, &h)
                        })
                        .collect();
                    append_tombstones(&dir, &body).unwrap();
                    "append"
                }
                45..=56 => {
                    let (p, h) = line(&mut rng);
                    let l = tombstone_line(&p, &h);
                    let cut = 1 + rng.below(l.len() as u64 - 1) as usize;
                    // An append that died part way: like every append, it
                    // cut a torn line off first. So torn lines never stack,
                    // and a later append that replaces one with whole lines
                    // always changes the file's length.
                    let path = dir.join(TOMBSTONES);
                    if let Ok(text) = std::fs::read(&path) {
                        let keep = text.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                        f.set_len(keep as u64).unwrap();
                    }
                    let mut f = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join(TOMBSTONES))
                        .unwrap();
                    f.write_all(&l.as_bytes()[..cut]).unwrap();
                    "torn append"
                }
                57..=66 => {
                    let mut all = lines_of(&dir);
                    all.retain(|_| rng.chance(60));
                    rename_in(&dir, &all);
                    "rewrite dropping lines"
                }
                67..=74 => {
                    let mut all = lines_of(&dir);
                    for _ in 0..1 + rng.below(6) {
                        all.push(line(&mut rng));
                    }
                    all.sort();
                    rename_in(&dir, &all);
                    "rewrite adding lines"
                }
                75..=78 => {
                    let _ = std::fs::remove_file(dir.join(TOMBSTONES));
                    "removal"
                }
                79..=84 => {
                    // Writers never cut below a newline; a reader that sees
                    // the file smaller reads it whole. Cut after a line, and
                    // seen by both readers before anything else happens,
                    // which is all a reader can promise for a change no
                    // writer makes: a torn line left by it and a torn
                    // append after it, cut and replaced by a line of the
                    // same length, would keep the file's length and stamp.
                    let path = dir.join(TOMBSTONES);
                    if let Ok(text) = std::fs::read(&path) {
                        let ends: Vec<usize> = std::iter::once(0)
                            .chain(
                                text.iter()
                                    .enumerate()
                                    .filter(|(_, b)| **b == b'\n')
                                    .map(|(i, _)| i + 1),
                            )
                            .collect();
                        let at = ends[rng.below(ends.len() as u64) as usize];
                        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                        f.set_len(at as u64).unwrap();
                        drop(f);
                        later_time(&path, &mut last_time);
                    }
                    for r in &readers {
                        assert_eq!(dead_of(r), whole(root), "seed {seed} step {step}: cut");
                    }
                    "cut below what was read"
                }
                85..=89 if packs_made < 8 => {
                    let items = batch(&format!("seed {seed} pack {packs_made}"));
                    hashes.extend(items.iter().map(|(h, _)| *h));
                    store.put_many(items).await.unwrap();
                    packs_made += 1;
                    "new pack"
                }
                90..=94 if ids.len() > 1 => {
                    let id = ids[rng.below(ids.len() as u64) as usize].clone();
                    std::fs::rename(idx(&id), aside(&id)).unwrap();
                    hidden.push(id);
                    "pack set aside"
                }
                95..=99 if !hidden.is_empty() => {
                    let id = hidden.swap_remove(rng.below(hidden.len() as u64) as usize);
                    std::fs::rename(aside(&id), idx(&id)).unwrap();
                    "pack published again"
                }
                _ => "nothing",
            };
            if matches!(
                did,
                "append" | "torn append" | "rewrite dropping lines" | "rewrite adding lines"
            ) {
                later_time(&dir.join(TOMBSTONES), &mut last_time);
            }
            for (i, r) in readers.iter().enumerate() {
                if rng.chance(70) {
                    assert_eq!(
                        dead_of(r),
                        whole(root),
                        "seed {seed} step {step}: reader {i} after {did}"
                    );
                }
            }
        }
    }
}

/// While a view holds the file it read, a file put in its place by
/// removing it and making a new one, longer than what was read, cannot
/// have its inode: the reader sees another file and reads it whole.
#[cfg(unix)]
#[tokio::test]
async fn a_new_file_in_place_of_the_one_read_is_read_whole() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join(PACKS_DIR);
    let store = FsBlobStore::new(root);
    let items = batch("inode");
    let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
    store.put_many(items).await.unwrap();
    let id = published_ids(&dir).unwrap().remove(0);
    let path = dir.join(TOMBSTONES);
    append_tombstones(&dir, &tombstone_line(&id, &hashes[0])).unwrap();
    let reader = PackSet::new(root, 1 << 20);
    assert_eq!(dead_of(&reader)[&id], HashSet::from([hashes[0]]));
    let mut held = std::fs::metadata(&path).unwrap().ino();
    for round in 0..20 {
        std::fs::remove_file(&path).unwrap();
        // Other lines than the old file's first one, and more of them.
        let body: String = (1..3 + round)
            .map(|i| tombstone_line(&id, &hashes[i % hashes.len()]))
            .collect();
        std::fs::write(&path, body).unwrap();
        assert_ne!(
            std::fs::metadata(&path).unwrap().ino(),
            held,
            "the file a view holds keeps its inode"
        );
        let got = dead_of(&reader);
        assert_eq!(got, whole(root), "round {round}");
        assert!(!got[&id].contains(&hashes[0]), "round {round}");
        // The reader holds this file now, and has let the one before go,
        // whose inode the next file may take (on tmpfs and ext4 it often
        // does): that one it never held a view of any more.
        held = std::fs::metadata(&path).unwrap().ino();
    }
}

/// K deletes of packed objects read the tombstones file about once in all,
/// not once per delete. Unix only: elsewhere a scan reads the file whole.
#[cfg(unix)]
#[tokio::test]
async fn deletes_read_the_tombstones_about_once_in_all() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let store = FsBlobStore::new(root);
    let mut hashes = Vec::new();
    for i in 0..10 {
        let items = batch(&format!("deletes {i}"));
        hashes.extend(items.iter().map(|(h, _)| *h));
        store.put_many(items).await.unwrap();
    }
    let before = store.packs.tombstone_bytes_read();
    for h in &hashes {
        store.delete(h).await.unwrap();
    }
    let read = store.packs.tombstone_bytes_read() - before;
    let len = std::fs::metadata(root.join(PACKS_DIR).join(TOMBSTONES))
        .unwrap()
        .len();
    assert_eq!(
        len as usize,
        hashes.len() * tombstone_line(&"0".repeat(64), &hashes[0]).len()
    );
    // Each delete reads the line the one before it wrote and its own, and a
    // byte before each: about twice the file. Whole reads would be about
    // K / 2 files.
    assert!(
        read <= 2 * len + 4 * hashes.len() as u64,
        "{read} bytes read for a {len}-byte file and {} deletes",
        hashes.len()
    );
    let reader = PackSet::new(root, 1 << 20);
    let v = reader.refresh().unwrap();
    for h in &hashes {
        assert!(v.locate(h).is_none());
    }
    assert_eq!(
        v.packs.iter().map(|(_, d)| d.len()).sum::<usize>(),
        hashes.len()
    );
}

/// A set that grows a few hashes at a time keeps few layers, and holds
/// every hash once.
#[test]
fn dead_sets_grow_in_few_layers() {
    let mut dead = crate::packset::Dead::default();
    let mut all = HashSet::new();
    for i in 0..5000u32 {
        let more: HashSet<Hash> = (0..1 + i % 3)
            .map(|j| Hash::of_blob(format!("{i} {j}").as_bytes()))
            .collect();
        // Some again.
        let again: HashSet<Hash> = all.iter().take(2).copied().collect();
        all.extend(more.iter().copied());
        dead = dead.with(more.into_iter().chain(again).collect());
        assert_eq!(dead.len(), all.len());
        assert!(dead.layers() <= 2 + (all.len() as f64).log2() as usize);
    }
    assert_eq!(dead.to_set(), all);
}
