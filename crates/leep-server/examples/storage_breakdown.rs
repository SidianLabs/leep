//! Where a filesystem blob store's bytes go: history packs and their
//! indexes, the live derived segments of each family, the GC mark
//! segments, and what else is loose or under `packs/`. Used by
//! `scripts/storage-aged.sh` for the aged storage measurement (≤2x Git at
//! rest). Reads a store no server is writing:
//!
//! ```sh
//! cargo run --release -p leep-server --example storage_breakdown -- <meta url> file://<dir>
//! ```
//!
//! Prints `part<TAB>bytes<TAB>count` lines; the parts add up to the blob
//! directory's file bytes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use leep_core::Hash;

#[derive(Default)]
struct Part {
    bytes: u64,
    count: u64,
}

fn add(parts: &mut BTreeMap<String, Part>, name: &str, bytes: u64) {
    let p = parts.entry(name.to_string()).or_default();
    p.bytes += bytes;
    p.count += 1;
}

fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let m = e.metadata().unwrap();
        if m.is_dir() {
            walk(&e.path(), out);
        } else {
            out.push((e.path(), m.len()));
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (meta_url, blob_url) = match args.as_slice() {
        [m, b, ..] if b.starts_with("file://") => (m.clone(), b.clone()),
        _ => {
            eprintln!("usage: storage_breakdown <meta url> file://<dir>");
            std::process::exit(2);
        }
    };
    let root = PathBuf::from(blob_url.strip_prefix("file://").unwrap());
    let meta = leep_meta::open_meta_store(&meta_url).await.unwrap();
    let blobs = leep_store::open_blob_store(&blob_url).unwrap();
    let repo = leep_derive::Repo::new(blobs.clone(), meta.clone());

    // What each stored loose file is, by hash.
    let mut named: HashMap<Hash, String> = HashMap::new();
    for fam in leep_derive::derived_segments::FAMILIES {
        match leep_derive::derived_segments::read_manifest(&repo, fam.id).await {
            Ok((_, leep_derive::derived_segments::ManifestRead::Read(m))) => {
                for s in &m.live {
                    named.insert(s.index, format!("segments {} index", fam.name));
                    named.insert(s.data, format!("segments {} data", fam.name));
                }
                for h in &m.retired {
                    named
                        .entry(*h)
                        .or_insert_with(|| format!("segments {} retired", fam.name));
                }
                println!("# family {}: {} live segments", fam.name, m.live.len());
            }
            Ok((None, _)) => {}
            Ok((Some(_), _)) => println!("# family {}: manifest unreadable", fam.name),
            Err(e) => println!("# family {}: {e}", fam.name),
        }
    }
    if let Ok(leep_derive::gc_segments::ManifestRead::Read(m)) =
        leep_derive::gc_segments::read_manifest(&repo).await
    {
        let marks: u64 = m.live.iter().map(|s| s.marks).sum();
        println!("# gc mark segments: {} live, {marks} marks", m.live.len());
        for s in &m.live {
            named.insert(s.hash, "gc mark segments".into());
        }
        for h in &m.retired {
            named
                .entry(*h)
                .or_insert_with(|| "gc mark segments retired".into());
        }
    }

    let prefixes = leep_derive::segment_blob_prefixes();
    let mut files = Vec::new();
    walk(&root, &mut files);
    let mut parts: BTreeMap<String, Part> = BTreeMap::new();
    let mut seen_loose: HashMap<Hash, ()> = HashMap::new();
    for (path, len) in files {
        let rel = path.strip_prefix(&root).unwrap();
        let comps: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let name = comps.last().cloned().unwrap_or_default();
        if comps.first().map(String::as_str) == Some("packs") {
            let part = if name.ends_with(".pack") {
                "history packs (.pack)"
            } else if name.ends_with(".idx") {
                "history packs (.idx)"
            } else {
                "packs/ other (tombstones, records, temp)"
            };
            add(&mut parts, part, len);
            continue;
        }
        let hash = (comps.len() == 2 && comps[0].len() == 2)
            .then(|| format!("{}{}", comps[0], comps[1]).parse::<Hash>().ok())
            .flatten();
        match hash {
            Some(h) => {
                seen_loose.insert(h, ());
                if let Some(n) = named.get(&h) {
                    add(&mut parts, n, len);
                } else {
                    let head = std::fs::read(&path).unwrap_or_default();
                    if prefixes.iter().any(|p| head.starts_with(p)) {
                        add(&mut parts, "segment blobs named by no manifest", len);
                    } else {
                        add(&mut parts, "loose history objects", len);
                    }
                }
            }
            None => add(&mut parts, "other files", len),
        }
    }
    // Live segments that are not loose sit in a pack (counted with it).
    for (h, n) in &named {
        if n.ends_with("retired") || seen_loose.contains_key(h) {
            continue;
        }
        if blobs.get(h).await.ok().flatten().is_some() {
            println!("# packed, counted in the packs: {n} {h}");
        } else {
            println!("# not stored: {n} {h}");
        }
    }
    let mut total = 0;
    for (name, p) in &parts {
        total += p.bytes;
        println!("{name}\t{}\t{}", p.bytes, p.count);
    }
    println!("blob store total\t{total}\t");
}
