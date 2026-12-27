//! The seed corpus, built from real encoders so every seed starts out valid
//! and the fuzzers mutate from realistic bytes. `fuzz/corpus/<target>/seed-*`
//! is this output; the `seeds_are_up_to_date` test fails when they drift, and
//! `LEEP_FUZZ_BLESS=1 cargo test -p leep-fuzz-targets` rewrites them.
//!
//! Files in the corpus that do not start with `seed-` (crash regressions,
//! hand-picked finds) are never touched here.

use std::collections::BTreeMap;

use leep_core::review::{Review, Verdict};
use leep_core::signature::{format_public_key, key_id, Signature};
use leep_core::{Changeset, FileChange, FileKind, Hash, RepoPath, TreeEntry, TreeNode};
use leep_derive::derived::history_pack::PackBuilder;
use leep_derive::derived::{
    ChunkRef, HistoryEntry, HistoryNode, NodeRef, SplitChange, StoredHistoryNode,
};
use leep_derive::search::trigram::{extract, BlobRow, Bloom};
use serde_json::json;

use crate::api::{fixture, route_index, JSON_TYPES};
use crate::text::COMMENT_EXTENSIONS;

pub struct Seed {
    pub target: &'static str,
    pub name: String,
    pub bytes: Vec<u8>,
}

struct Out(Vec<Seed>);

impl Out {
    fn add(&mut self, target: &'static str, name: &str, bytes: impl Into<Vec<u8>>) {
        self.0.push(Seed {
            target,
            name: format!("seed-{name}"),
            bytes: bytes.into(),
        });
    }
}

fn path(p: &str) -> RepoPath {
    RepoPath::new(p).unwrap()
}

fn id(n: u8) -> leep_core::ChangesetId {
    leep_core::ChangesetId(Hash::of_blob(&[n]))
}

fn with_prefix(b: u8, rest: &[u8]) -> Vec<u8> {
    let mut v = vec![b];
    v.extend_from_slice(rest);
    v
}

/// A deterministic spread of trigram codes, enough to need a dense filter.
fn many_codes(n: u64) -> Vec<u32> {
    (0..n)
        .map(|i| {
            let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) & 0xFF_FFFF) as u32
        })
        .collect()
}

fn objects(out: &mut Out) {
    let f = fixture();
    let merge = Changeset {
        parents: vec![f.tip.id(), f.root.id()],
        author: "Merger <m@example.com>".into(),
        timestamp: 1_760_000_200,
        message: "merge".into(),
        changes: BTreeMap::from([(
            path("bin/run"),
            FileChange::Modify {
                content: Hash::of_blob(b"#!/bin/sh\n"),
                kind: FileKind::Executable,
                size: 10,
            },
        )]),
        extra: BTreeMap::from([("review.note".into(), "ok".into())]),
    };
    let link = Changeset {
        parents: vec![],
        author: String::new(),
        timestamp: -1,
        message: String::new(),
        changes: BTreeMap::from([
            (
                path("link"),
                FileChange::Modify {
                    content: Hash::of_blob(b"target"),
                    kind: FileKind::Symlink,
                    size: 6,
                },
            ),
            (path("gone"), FileChange::Delete),
        ]),
        extra: BTreeMap::new(),
    };
    for (name, cs) in [
        ("root", &f.root),
        ("tip", &f.tip),
        ("merge", &merge),
        ("symlink-delete", &link),
    ] {
        out.add("changeset", name, cs.encode());
    }
    let empty = Changeset {
        parents: vec![],
        author: "x".into(),
        timestamp: 0,
        message: String::new(),
        changes: BTreeMap::new(),
        extra: BTreeMap::new(),
    };
    out.add("changeset", "empty", empty.encode());

    let mut tree = TreeNode::default();
    tree.entries.insert(
        "a.txt".into(),
        TreeEntry::File {
            content: Hash::of_blob(b"hello\n"),
            kind: FileKind::Regular,
            size: 6,
        },
    );
    tree.entries.insert(
        "run.sh".into(),
        TreeEntry::File {
            content: Hash::of_blob(b"#!/bin/sh\n"),
            kind: FileKind::Executable,
            size: 10,
        },
    );
    tree.entries.insert(
        "src".into(),
        TreeEntry::Dir {
            tree: TreeNode::empty_hash(),
        },
    );
    out.add("tree_node", "mixed", tree.encode());
    out.add("tree_node", "empty", TreeNode::default().encode());

    // History packs: one node each, as a derivation writes them.
    let pack = |node: StoredHistoryNode, key: Option<StoredHistoryNode>| {
        let mut b = PackBuilder::new(id(9));
        let at = b.stage(node, key.map(std::sync::Arc::new));
        b.finish(at).value.to_vec()
    };
    let elsewhere = NodeRef {
        cs: id(3),
        part: 2,
        idx: 1,
    };
    let mut hist = HistoryNode::default();
    hist.entries.insert(
        "a".into(),
        HistoryEntry::Leaf {
            changed: vec![id(1)],
        },
    );
    hist.entries.insert(
        "d".into(),
        HistoryEntry::Tree {
            changed: vec![id(1), id(2)],
            node: elsewhere,
        },
    );
    out.add(
        "history_node",
        "leaf-and-tree",
        pack(StoredHistoryNode::Flat(hist.clone()), None),
    );
    let mut wider = hist.clone();
    wider.entries.insert(
        "b".into(),
        HistoryEntry::Leaf {
            changed: vec![id(9)],
        },
    );
    let patch = StoredHistoryNode::Patch {
        base: elsewhere,
        over: HistoryNode {
            entries: wider
                .entries
                .iter()
                .filter(|(n, _)| n.as_str() != "d")
                .map(|(n, e)| (n.clone(), e.clone()))
                .collect(),
        },
    };
    out.add(
        "history_node",
        "patch",
        pack(patch, Some(StoredHistoryNode::Flat(hist))),
    );
    out.add(
        "history_node",
        "empty",
        pack(StoredHistoryNode::Flat(HistoryNode::default()), None),
    );
    let refs = vec![
        ChunkRef {
            first: "a".into(),
            node: elsewhere,
        },
        ChunkRef {
            first: "m".into(),
            node: elsewhere,
        },
    ];
    out.add(
        "history_node",
        "split",
        pack(StoredHistoryNode::Split(refs.clone()), None),
    );
    let split_patch = StoredHistoryNode::SplitPatch {
        base: elsewhere,
        refs: [
            (
                "a".to_string(),
                Some(SplitChange {
                    node: elsewhere,
                    next: Some("m".into()),
                }),
            ),
            ("q".to_string(), None),
        ]
        .into(),
    };
    out.add(
        "history_node",
        "split-patch",
        pack(split_patch, Some(StoredHistoryNode::Split(refs))),
    );

    let pk = [7u8; 32];
    let sig = Signature {
        key_id: key_id(&pk),
        public_key: pk,
        sig: [9; 64],
    };
    out.add("signature", "plain", sig.encode());

    for (name, verdict, comment) in [
        ("approve", Verdict::Approve, "looks good"),
        ("reject", Verdict::Reject, ""),
    ] {
        let r = Review {
            reviewer: "alice".into(),
            verdict,
            comment: comment.into(),
            timestamp: 1_760_000_300,
        };
        out.add("review", name, r.encode());
    }
    out.add(
        "blob_batch",
        "empty",
        leep_core::blob_batch::Encoder::new().finish(),
    );
    let mut batch = leep_core::blob_batch::Encoder::new();
    batch.blob(&Hash::of_blob(b"hello\n"), b"hello\n");
    batch.missing(&Hash::of_blob(b"gone"));
    batch.blob(&Hash::of_blob(b""), b"");
    out.add("blob_batch", "blobs-and-missing", batch.finish());
    let mut batch = leep_core::blob_batch::Encoder::with_zstd();
    let text = b"fn main() {}\n".repeat(40);
    let frame = leep_core::blob_batch::pack(&text).expect("text packs");
    batch.zstd(&Hash::of_blob(&text), text.len() as u64, &frame);
    batch.blob(&Hash::of_blob(b"hello\n"), b"hello\n");
    batch.missing(&Hash::of_blob(b"gone"));
    out.add("blob_batch", "zstd-blob-and-missing", batch.finish());
    out.add(
        "blob_upload",
        "no-blobs",
        leep_core::blob_batch::Encoder::new().finish(),
    );
    let mut upload = leep_core::blob_batch::Encoder::new();
    upload.blob(&Hash::of_blob(b"hello\n"), b"hello\n");
    out.add("blob_upload", "one-blob", upload.finish());
    let mut upload = leep_core::blob_batch::Encoder::new();
    for d in [&b"a"[..], b"", b"third"] {
        upload.blob(&Hash::of_blob(d), d);
    }
    out.add("blob_upload", "three-blobs", upload.finish());
}

fn rows(out: &mut Out) {
    let text = b"fn main() {\n    println!(\"hello, world\");\n}\n";
    out.add("blob_trigrams_row", "text", BlobRow::of(text).encode());
    out.add("blob_trigrams_row", "empty", BlobRow::of(b"").encode());
    out.add(
        "blob_trigrams_row",
        "binary",
        BlobRow::of(b"\0\x01\x02").encode(),
    );
    out.add(
        "blob_trigrams_row",
        "too-large",
        BlobRow::NotIndexed(leep_derive::search::trigram::Skip::TooLarge).encode(),
    );
    out.add(
        "blob_trigrams_row",
        "multibyte",
        BlobRow::of("héllo wörld ✓ 日本語".as_bytes()).encode(),
    );

    let mut sparse = Bloom::default();
    extract(text).into_iter().for_each(|c| sparse.insert(c));
    out.add("tree_trigrams_row", "sparse", sparse.encode());
    out.add("tree_trigrams_row", "empty", Bloom::default().encode());
    let mut dense = Bloom::default();
    many_codes(30_000).into_iter().for_each(|c| dense.insert(c));
    let enc = dense.encode();
    assert_eq!(enc[0], 1, "the seed must be a dense filter");
    out.add("tree_trigrams_row", "dense", enc);
    out.add("tree_trigrams_row", "saturated", vec![3u8]);
    out.add(
        "tree_trigrams_row",
        "patch",
        sparse.patch_on(&leep_core::Hash([1; 32]), &Bloom::default()),
    );

    out.add("trigram_codec", "rust", text);
    out.add("trigram_codec", "binary", b"\xff\xfe\0abc");
    out.add("trigram_codec", "repeated", b"aaaaaaaaaaaaaaaaaaaaaaaa");

    let t = 1_760_000_000i64.to_be_bytes();
    for (i, kind) in ["claim", "condemned", "rescue"].iter().enumerate() {
        out.add("gc_rows", kind, with_prefix(i as u8, &t));
    }
    for (state, name) in ["deleting", "abandoned", "deleted"].iter().enumerate() {
        let mut v = t.to_vec();
        v.push(state as u8);
        out.add("gc_rows", name, with_prefix(3, &v));
    }
    out.add(
        "gc_rows",
        "negative-time",
        with_prefix(0, &(-5i64).to_be_bytes()),
    );
    let manifest = leep_derive::gc_segments::Manifest {
        live: vec![leep_derive::gc_segments::SegmentRef {
            hash: leep_core::Hash([2; 32]),
            marks: 3,
        }],
        rows_retired: true,
        retired: vec![leep_core::Hash([4; 32])],
    };
    out.add(
        "gc_rows",
        "mark-manifest",
        with_prefix(4, &manifest.encode()),
    );
    let (_, segment) = leep_derive::gc_segments::encode_segment(
        &[leep_core::Hash([1; 32]), leep_core::Hash([5; 32])],
        7,
    );
    out.add("gc_rows", "mark-segment", with_prefix(5, &segment));
    out.add(
        "gc_rows",
        "doom-seen",
        with_prefix(
            6,
            &leep_derive::gc::seen_value(1_760_000_000, 1_760_000_600),
        ),
    );

    {
        use leep_derive::derived_segments::codec;
        let entry = |b: u8, g: u64| {
            let mut v = id(b).0.as_bytes().to_vec();
            v.extend_from_slice(&g.to_be_bytes());
            v
        };
        let rows = vec![
            codec::SealRow {
                key: id(1).0,
                order: 1,
                values: vec![(codec::COL_SKIPLIST, bytes::Bytes::new())],
            },
            codec::SealRow {
                key: id(2).0,
                order: 2,
                values: vec![(codec::COL_SKIPLIST, entry(1, 1).into())],
            },
            codec::SealRow {
                key: id(3).0,
                order: 3,
                values: vec![(
                    codec::COL_SKIPLIST,
                    [entry(2, 2), entry(7, 1)].concat().into(),
                )],
            },
        ];
        let (enc, _) = codec::encode(codec::FAMILY_CHANGESET, &rows, 7).unwrap();
        let mut pair = vec![1u8];
        pair.extend_from_slice(&(enc.index.1.len() as u16).to_be_bytes());
        pair.extend_from_slice(&enc.index.1);
        pair.extend_from_slice(&enc.data.1);
        out.add("derived_segment", "skiplists", pair);
        let m = codec::Manifest {
            family: codec::FAMILY_CHANGESET,
            seq: 3,
            live: vec![enc.seg],
            retired: vec![Hash([4; 32])],
        };
        out.add("derived_segment", "manifest", with_prefix(0, &m.encode()));

        // Family changeset-v2 (ADR 0105): every column, and a merge's
        // log filter with a stop.
        use leep_derive::derived::{FilterRow, Level};
        let filter = |depth: u64, stop: Option<u8>| {
            FilterRow {
                depth,
                last_merge: 0,
                levels: (0..leep_derive::derived::level_count(depth))
                    .map(|j| Level::of(vec![7 + j as u64, 1 << 40]))
                    .collect(),
                stops: stop.map(|b| vec![Some((1, id(b)))]).unwrap_or_default(),
            }
            .encode()
        };
        let rows: Vec<codec::SealRow> = (1u8..=3)
            .map(|b| codec::SealRow {
                key: id(b).0,
                order: b as u64,
                values: vec![
                    (
                        codec::COL_GENERATION,
                        (b as u64).to_be_bytes().to_vec().into(),
                    ),
                    (codec::COL_LAST_MERGE, 0u64.to_be_bytes().to_vec().into()),
                    (codec::COL_ROOT_TREE, Hash([b; 32]).0.to_vec().into()),
                    (
                        codec::COL_LOG_FILTER,
                        filter(b as u64 - 1, (b == 3).then_some(9)),
                    ),
                ],
            })
            .collect();
        let (enc, bad) = codec::encode(codec::FAMILY_CHANGESET_V2, &rows, 7).unwrap();
        assert!(bad.is_empty());
        let mut pair = vec![1u8];
        pair.extend_from_slice(&(enc.index.1.len() as u16).to_be_bytes());
        pair.extend_from_slice(&enc.index.1);
        pair.extend_from_slice(&enc.data.1);
        out.add("derived_segment", "changeset-v2", pair);
        let m = codec::Manifest {
            family: codec::FAMILY_CHANGESET_V2,
            seq: 4,
            live: vec![enc.seg],
            retired: vec![],
        };
        out.add(
            "derived_segment",
            "manifest-changeset-v2",
            with_prefix(0, &m.encode()),
        );

        // Family content-v1 (ADR 0106): code search rows verbatim, every
        // column, a patch of each kind on its keyframe.
        use leep_derive::search::trigram::{BlobRow, Bloom};
        let set: Vec<u32> = (0..40).map(|i| i * 977 + 3).collect();
        let whole = BlobRow::Trigrams(set.clone()).encode();
        let blob_patch = leep_derive::search::trigram::blob_patch_on(
            &[set.as_slice(), &[1 << 23]].concat(),
            &Hash([1; 32]),
            &set,
        );
        let mut f = Bloom::default();
        for c in &set {
            f.insert(*c);
        }
        let mut g = f.clone();
        g.insert(5);
        let rows = vec![
            codec::SealRow {
                key: Hash([1; 32]),
                order: 0,
                values: vec![
                    (codec::COL_BLOB_TRIGRAMS, whole.clone().into()),
                    (codec::COL_BLOB_KEYFRAME, whole.into()),
                ],
            },
            codec::SealRow {
                key: Hash([2; 32]),
                order: 1,
                values: vec![(codec::COL_BLOB_TRIGRAMS, blob_patch.into())],
            },
            codec::SealRow {
                key: Hash([3; 32]),
                order: 2,
                values: vec![
                    (codec::COL_TREE_TRIGRAMS, f.encode_row().into()),
                    (codec::COL_TREE_KEYFRAME, f.encode_row().into()),
                ],
            },
            codec::SealRow {
                key: Hash([4; 32]),
                order: 3,
                values: vec![(
                    codec::COL_TREE_TRIGRAMS,
                    g.patch_on(&Hash([3; 32]), &f).into(),
                )],
            },
            codec::SealRow {
                key: Hash([5; 32]),
                order: 4,
                values: vec![(codec::COL_TREE_TRIGRAMS, vec![3u8].into())],
            },
        ];
        let (enc, bad) = codec::encode(codec::FAMILY_CONTENT, &rows, 7).unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        let mut pair = vec![1u8];
        pair.extend_from_slice(&(enc.index.1.len() as u16).to_be_bytes());
        pair.extend_from_slice(&enc.index.1);
        pair.extend_from_slice(&enc.data.1);
        out.add("derived_segment", "content-v1", pair);
        let m = codec::Manifest {
            family: codec::FAMILY_CONTENT,
            seq: 5,
            live: vec![enc.seg],
            retired: vec![],
        };
        out.add(
            "derived_segment",
            "manifest-content-v1",
            with_prefix(0, &m.encode()),
        );
    }

    let mut skip = Vec::new();
    for (n, generation) in [(1u8, 7u64), (2, 6), (3, 4)] {
        skip.extend_from_slice(id(n).0.as_bytes());
        skip.extend_from_slice(&generation.to_be_bytes());
    }
    out.add("skiplist_row", "three", skip);
    out.add("skiplist_row", "empty", b"");

    use leep_core::squash_of::{SquashHeld, SquashOf};
    let of = SquashOf {
        tip: id(1),
        holds: vec![id(1), id(2)],
    };
    out.add("squash_rows", "squash-of", with_prefix(0, &of.encode()));
    let held = SquashHeld::default()
        .with(id(3))
        .unwrap()
        .with(id(2))
        .unwrap();
    out.add("squash_rows", "squash-held", with_prefix(1, &held.encode()));
    out.add(
        "squash_rows",
        "squash-held-empty",
        with_prefix(1, &SquashHeld::default().encode()),
    );
}

/// The fixture's first changeset with a file of it, landed on `main`.
fn submit_seed(f: &crate::api::Fixture) -> Vec<u8> {
    let mut files = leep_core::blob_batch::Encoder::new();
    files.blob(&Hash::of_blob(f.blobs[0]), f.blobs[0]);
    leep_core::submit::encode(&leep_core::submit::Parts {
        changeset: &serde_json::to_vec(&f.root).unwrap(),
        land: Some(
            json!({ "changeset": f.root.id().to_string(), "target_ref": "main" })
                .to_string()
                .as_bytes(),
        ),
        files: &files.finish(),
    })
    .unwrap()
}

fn api(out: &mut Out) {
    let f = fixture();
    let (tip, root) = (f.tip.id().to_string(), f.root.id().to_string());
    let blob = Hash::of_blob(f.blobs[0]).to_string();
    let key = format!(
        "ed25519:{}",
        "5866666666666666666666666666666666666666666666666666666666666666"
    );
    let sig = "ab".repeat(64);

    let bodies = [
        ("MissingBlobsRequest", json!({ "hashes": [blob] })),
        (
            "BlobBatchRequest",
            json!({ "hashes": [blob], "max_bytes": 1024 }),
        ),
        ("BlobUploadResponse", json!({ "stored": 3 })),
        ("Changeset", serde_json::to_value(&f.tip).unwrap()),
        (
            "AddSignatureRequest",
            json!({ "public_key": key, "signature": sig }),
        ),
        (
            "AddReviewRequest",
            json!({ "verdict": "approve", "comment": "ok" }),
        ),
        (
            "CasRefRequest",
            json!({ "expected": null, "new": tip, "operation": "cas", "message": "m" }),
        ),
        (
            "MergeRequest",
            json!({ "parents": [tip, root], "message": "merge",
                    "authorship": { "author": "a", "timestamp": 1 }, "extra": { "k": "v" } }),
        ),
        ("RebaseRequest", json!({ "changeset": tip, "onto": root })),
        (
            "LandedCopiesRequest",
            json!({ "onto": tip, "changesets": [root, tip] }),
        ),
        ("LandedCopiesResponse", json!({ "copies": [tip, null] })),
        (
            "LandAnswer",
            json!({ "status": "landed", "landed": tip, "rebased": true, "attempts": 1,
                    "moved": false,
                    "skipped": [{ "changeset": tip, "reason": "original_in_history",
                                  "evidence": root },
                                { "changeset": root, "reason": "a_reason_added_later" }] }),
        ),
        (
            "LandRequest",
            json!({ "changeset": tip, "target_ref": "main" }),
        ),
        ("ErrorResponse", json!({ "error": "bad" })),
        ("MissingBlobsResponse", json!({ "missing": [blob] })),
        ("CasRefResponse", json!({ "ok": true, "current": tip })),
        (
            "LandResponse",
            json!({ "status": "landed", "landed": tip, "rebased": false, "attempts": 1 }),
        ),
        ("MergeResponse", json!({ "status": "merged", "id": tip })),
        (
            "RebaseResponse",
            json!({ "status": "conflicts", "conflicts": [], "clean": {} }),
        ),
        (
            "SignaturesResponse",
            json!({ "signatures": [{ "key_id": "k", "name": "n", "public_key": key }], "verified": true }),
        ),
        (
            "SearchResponse",
            json!({ "matches": [{ "path": "a.txt", "line_number": 1, "line": "hello",
                                  "ranges": [{ "start": 0, "end": 5 }] }], "truncated": false }),
        ),
    ];
    for (name, body) in bodies {
        let idx = JSON_TYPES
            .iter()
            .position(|(n, _)| *n == name)
            .unwrap_or_else(|| panic!("unknown JSON type {name}"));
        out.add(
            "api_json",
            name,
            with_prefix(idx as u8, body.to_string().as_bytes()),
        );
    }

    // One seed per route with default values and a plausible body.
    let bodies: BTreeMap<&str, serde_json::Value> = BTreeMap::from([
        ("/v1/blobs/missing", json!({ "hashes": [blob] })),
        ("/v1/blobs/batch", json!({ "hashes": [blob] })),
        ("/v1/changesets", serde_json::to_value(&f.tip).unwrap()),
        (
            "/v1/changesets/{}/signatures",
            json!({ "public_key": key, "signature": sig }),
        ),
        (
            "/v1/changesets/{}/reviews",
            json!({ "verdict": "reject", "comment": "no" }),
        ),
        ("/v1/refs/{}", json!({ "expected": null, "new": tip })),
        (
            "/v1/merge",
            json!({ "parents": [tip, root], "message": "m", "authorship": { "author": "a" } }),
        ),
        ("/v1/rebase", json!({ "changeset": tip, "onto": root })),
        (
            "/v1/landed-copies",
            json!({ "onto": tip, "changesets": [root] }),
        ),
        (
            "/v1/land",
            json!({ "changeset": root, "target_ref": "main" }),
        ),
    ]);
    let routes = [
        ("GET", "/v1/health"),
        ("POST", "/v1/blobs/missing"),
        ("POST", "/v1/blobs/batch"),
        ("GET", "/v1/blobs/{}"),
        ("PUT", "/v1/blobs/{}"),
        ("POST", "/v1/changesets"),
        ("GET", "/v1/changesets/{}"),
        ("GET", "/v1/changesets/{}/signatures"),
        ("POST", "/v1/changesets/{}/signatures"),
        ("GET", "/v1/changesets/{}/reviews"),
        ("POST", "/v1/changesets/{}/reviews"),
        ("GET", "/v1/changesets/{}/review-status"),
        ("GET", "/v1/refs"),
        ("GET", "/v1/refs/{}"),
        ("POST", "/v1/refs/{}"),
        ("GET", "/v1/reflog?before={}&limit={}"),
        ("GET", "/v1/reflog/{}"),
        ("GET", "/v1/resolve/{}"),
        ("GET", "/v1/tree/{}?path={}"),
        ("GET", "/v1/files/{}?prefix={}"),
        ("GET", "/v1/file/{}?path={}"),
        (
            "GET",
            "/v1/log/{}?path={}&limit={}&follow={}&author={}&extra={}",
        ),
        ("GET", "/v1/last-change/{}?path={}"),
        (
            "GET",
            "/v1/diff?from={}&to={}&prefix={}&renames={}&rename_threshold={}",
        ),
        ("GET", "/v1/blame/{}?path={}"),
        ("GET", "/v1/provenance/{}?path={}&limit={}"),
        (
            "GET",
            "/v1/search/{}?q={}&regex={}&i={}&path={}&glob={}&limit={}",
        ),
        ("GET", "/v1/merge-base?a={}&b={}"),
        ("POST", "/v1/merge"),
        ("POST", "/v1/rebase"),
        ("POST", "/v1/land"),
        ("POST", "/v1/landed-copies"),
        ("POST", "/v1/blobs/upload"),
        ("POST", "/v1/submit"),
    ];
    for (method, tpl) in routes {
        let mut v = vec![route_index(method, tpl) as u8, 0xFF];
        match (method, bodies.get(tpl)) {
            (_, Some(b)) => v.extend_from_slice(b.to_string().as_bytes()),
            ("PUT", _) => v.extend_from_slice(f.blobs[0]),
            (_, None) if tpl == "/v1/blobs/upload" => {
                let mut e = leep_core::blob_batch::Encoder::new();
                e.blob(&Hash::of_blob(f.blobs[0]), f.blobs[0]);
                v.extend_from_slice(&e.finish());
            }
            (_, None) if tpl == "/v1/submit" => {
                let body = submit_seed(&f);
                out.add("submit_body", "land", body.clone());
                v.extend_from_slice(&body);
            }
            _ => {}
        }
        let name = format!(
            "{:02}-{method}{}",
            route_index(method, tpl),
            tpl.split(['{', '?'])
                .next()
                .unwrap()
                .trim_end_matches('/')
                .replace('/', "-")
        );
        out.add("server_router", &name, v);
    }
    // Holes filled from the input: odd values, fixture ids and raw requests.
    let log = route_index(
        "GET",
        "/v1/log/{}?path={}&limit={}&follow={}&author={}&extra={}",
    );
    out.add(
        "server_router",
        "log-odd-values",
        [&[log as u8][..], b"\x00\x00\xff\x00maybe\x00\x00:"].concat(),
    );
    let tree = route_index("GET", "/v1/tree/{}?path={}");
    out.add(
        "server_router",
        "tree-root-id",
        [&[tree as u8, 1, 0][..], b"..%/x"].concat(),
    );
    out.add(
        "server_router",
        "raw-unknown",
        [&[0x80][..], b"/v1/nope"].concat(),
    );
    out.add(
        "server_router",
        "raw-long-ref",
        [&[0x81][..], b"/v1/refs/a%00b%2e%2e/..", &[0xFF], b"{}"].concat(),
    );
}

fn files(out: &mut Out) {
    out.add(
        "owners",
        "plain",
        "alice\nbob  # reviewer\n\n# nothing\nnoparent\n",
    );
    out.add(
        "owners",
        "bom-crlf",
        "\u{feff}carol\r\n  dave smith \r\n#x\r\n",
    );
    out.add("owners", "empty", "");

    out.add(
        "review_policy",
        "full",
        r#"{ "refs": ["main"], "auto_approve": ["comment_only", "whitespace_only", "docs_only"], "docs_globs": ["**/*.md", "docs/**"] }"#,
    );
    out.add("review_policy", "empty", "{}");
    out.add(
        "review_policy",
        "bad-rule",
        r#"{ "auto_approve": ["nope"] }"#,
    );
    out.add(
        "review_policy",
        "unknown-field",
        r#"{ "refs": [], "extra": 1 }"#,
    );

    let key = "ed25519:5866666666666666666666666666666666666666666666666666666666666666";
    out.add(
        "signing_keys",
        "one-key",
        format!(r#"{{ "keys": [ {{ "name": "ada", "public_key": "{key}" }} ] }}"#),
    );
    out.add("signing_keys", "empty", r#"{ "keys": [] }"#);
    out.add(
        "signing_keys",
        "short-key",
        r#"{ "keys": [ { "name": "x", "public_key": "ed25519:00" } ] }"#,
    );
    out.add(
        "signing_keys",
        "weak-key",
        format!(
            r#"{{ "keys": [ {{ "name": "w", "public_key": "{}" }} ] }}"#,
            format_public_key(&{
                let mut k = [0u8; 32];
                k[0] = 1;
                k
            })
        ),
    );

    let digest = format!("blake3:{}", Hash::of_blob(b"token").to_hex());
    out.add(
        "auth_tokens",
        "two-roles",
        format!(
            r#"{{ "tokens": [ {{ "name": "ci", "role": "write", "hash": "{digest}" }}, {{ "name": "viewer", "role": "read", "hash": "{digest}" }} ] }}"#
        ),
    );
    out.add("auth_tokens", "empty", r#"{ "tokens": [] }"#);
    out.add(
        "auth_tokens",
        "plaintext",
        r#"{ "tokens": [ { "name": "x", "role": "write", "hash": "secret" } ] }"#,
    );
}

/// One small, awkward snippet per language: markers inside strings, nested
/// and unterminated comments, raw strings, heredocs and templates.
fn snippets() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        ("rs", "// c\nfn f<'a>(x: &'a str) -> char { /* /* nested */ */ let s = r#\"// not\"#; '\\'' }\n"),
        ("c", "int a = 1; /* c */ char *s = \"/* not */\"; // end\n#define X 1 // m\n"),
        ("h", "#ifndef H\n#define H /* guard */\n#endif\n"),
        ("cc", "auto s = R\"(// raw)\"; // c\n"),
        ("cpp", "int main() { return 0; } // done\n/* open"),
        ("hpp", "template <class T> struct S {}; /* c */\n"),
        ("java", "class A { String s = \"a\\u0022 // x\"; } // c\n"),
        ("js", "const r = a / b / c; // c\nconst t = `${x} // y`; /* z */\n"),
        ("ts", "let x: number = 1; // c\nconst re = /[/]*/g;\n"),
        ("jsx", "const e = <div>{/* c */}// text</div>;\n"),
        ("tsx", "const e = <A b=\"//\" />; // c\n"),
        ("go", "package main // c\nvar s = `raw // not`\n//go:build linux\n"),
        ("swift", "let s = \"\\(1) // x\" // c\n/* a /* b */ c */\n"),
        ("kt", "val s = \"\"\"raw // not\"\"\" // c\n"),
        ("scala", "val s = \"a\" // c\n/** doc */ object O\n"),
        ("cs", "var s = @\"// verbatim\"; // c\nvar i = $\"{x}\";\n"),
        ("py", "# c\ns = '# not'\nt = \"\"\"doc # not\"\"\"  # c\nif x:\n    y = 1  # tail\n"),
        ("sh", "echo '# not' # c\ncat <<EOF\n# not\nEOF\n"),
        ("bash", "x=${y#*#} # c\necho \"$((1#1))\"\n"),
        ("rb", "puts \"a#{b}\" # c\n=begin\nblock\n=end\n"),
        ("pl", "my $s = 'a#b'; # c\n=pod\ndoc\n=cut\n"),
        ("toml", "a = \"x # y\" # c\nb = '''m\n# not\n'''\n"),
        ("yaml", "a: 'x # y' # c\nb: |\n  # literal block\n"),
        ("yml", "- a # c\n- \"b # d\"\n"),
    ])
}

fn text(out: &mut Out) {
    for (n, ext) in COMMENT_EXTENSIONS.iter().enumerate() {
        let snippet = snippets()[ext];
        // The same text twice, then a comment-only edit of it.
        let edited = format!("{snippet}\n");
        let mut v = vec![n as u8];
        v.extend_from_slice(snippet.as_bytes());
        v.push(0);
        v.extend_from_slice(edited.as_bytes());
        out.add("comment_lexer", ext, v);
    }

    // Deleted and added counts, threshold, pair limit; (path, kind, body)
    // per file; then the bodies.
    let bodies = b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n".to_vec();
    let mut similar = vec![1, 1, 50, 255, 0, 0, 0, 3, 0, 1];
    similar.extend_from_slice(&bodies);
    out.add("rename_detection", "similar", similar);
    let mut exact = vec![2, 2, 50, 255, 0, 0, 0, 1, 0, 0, 2, 1, 1, 3, 0, 1];
    exact.extend_from_slice(&bodies);
    out.add("rename_detection", "exact-and-mode", exact);
    let mut symlinks = vec![2, 2, 0, 255, 0, 2, 0, 1, 2, 0, 2, 2, 1, 3, 2, 1];
    symlinks.extend_from_slice(&bodies);
    out.add("rename_detection", "symlinks", symlinks);
    let mut limited = vec![
        3, 3, 10, 4, 0, 0, 0, 1, 0, 1, 2, 0, 2, 4, 0, 2, 3, 0, 3, 5, 0, 3,
    ];
    limited.extend_from_slice(&bodies);
    out.add("rename_detection", "pair-limit", limited);

    for (name, s) in [
        ("branch", "feature/login"),
        ("tag", "tags/v1.0"),
        ("dotdot", "a..b"),
        ("lock", "x.lock"),
        ("at-brace", "a@{1}"),
        ("hex", &"ab".repeat(32)),
        ("space", "a b"),
        ("unicode", "caf\u{e9}"),
    ] {
        out.add("ref_name", name, s);
    }
    for (name, s) in [
        ("file", "src/lib.rs"),
        ("top", "README"),
        ("dotdot", "a/../b"),
        ("slashes", "/a//b/"),
        ("nul", "a\0b"),
        ("unicode", "d\u{e9}j\u{e0}/vu"),
    ] {
        out.add("repo_path", name, s);
    }

    for (name, flags, pattern, haystack) in [
        ("literal", 0u8, "needle", "hay needle hay\n"),
        ("literal-ci", 2, "NeEdLe", "hay needle hay\n"),
        ("regex-alt", 1, "foo|ba[rz]+", "xbazz\nfoo\n"),
        ("regex-class-ci", 3, "[a-c]x{2,3}d", "AXXD\n"),
        (
            "regex-anchor",
            1,
            "^fn \\w+\\(",
            "pub fn main() {}\nfn run() {}\n",
        ),
        (
            "regex-unicode",
            3,
            "stra\u{df}e",
            "STRASSE strasse stra\u{df}e\n",
        ),
        ("regex-group", 1, "(ab){3}c", "ababab c ababc abababc\n"),
    ] {
        let mut v = vec![flags];
        v.extend_from_slice(pattern.as_bytes());
        v.push(0);
        v.extend_from_slice(haystack.as_bytes());
        out.add("search_plan", name, v);
    }

    let hash = Hash::of_blob(b"x").to_hex();
    let key = "ed25519:5866666666666666666666666666666666666666666666666666666666666666";
    for (name, s) in [
        ("duration-days", "7d".to_string()),
        ("duration-bare", "90".to_string()),
        ("duration-huge", "99999999999999999999d".to_string()),
        ("extra-kv", "agent.model:test:x".to_string()),
        ("hash", hash.clone()),
        ("hash-upper", hash.to_uppercase()),
        ("public-key", key.to_string()),
        ("signature", "cd".repeat(64)),
    ] {
        out.add("arg_parsers", name, s);
    }
}

/// Every seed, in a stable order.
pub fn all() -> Vec<Seed> {
    let mut out = Out(Vec::new());
    objects(&mut out);
    rows(&mut out);
    api(&mut out);
    files(&mut out);
    text(&mut out);
    out.0
}
