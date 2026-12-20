//! Derived-data row decoders: code search rows, GC rows, skiplists and
//! squash rows.

use leep_derive::derived::{SkipEntry, Skiplist};
use leep_derive::gc;
use leep_derive::search::trigram::{extract, BlobRow, Bloom, Probe, TreeRow, BLOOM_BITS};

/// Distinct trigram codes to probe a row with: the codes in `set`, plus
/// neighbours that are probably absent.
fn probe_codes(from: &[u32]) -> Vec<u32> {
    let mut codes: Vec<u32> = from.iter().copied().take(8).collect();
    for c in from.iter().copied().take(4) {
        codes.push(c.wrapping_add(1) & 0xFF_FFFF);
        codes.push(c ^ 0x80_0000);
    }
    codes
}

pub fn blob_trigrams_row(data: &[u8]) {
    // The probe reads rows lazily and must never panic on a corrupt one.
    let junk = Probe::new(vec![0, 1, 0x61_6263, 0xFF_FFFF]);
    let _ = junk.blob(data);
    let _ = junk.tree(data, None);

    // A `blob-trigrams-v2` row (ADR 0102): a patch applies to a keyframe or
    // is rejected, and probes as the set it stands for.
    let keyframe = BlobRow::of(b"abcd keyframe text, xyz").encode();
    let _ = junk.blob_stored(data, Some(&keyframe));
    if let Ok(BlobRow::Trigrams(set)) = BlobRow::of_stored(data, Some(&keyframe)) {
        assert!(set.windows(2).all(|w| w[0] < w[1]), "sorted and distinct");
        let mut codes = probe_codes(&set);
        codes.extend([0x61_6263, 0x78_797a]);
        let probe = Probe::new(codes.clone());
        let present = probe
            .blob_stored(data, Some(&keyframe))
            .expect("a row that applies must probe")
            .expect("an indexed row");
        for c in codes {
            assert_eq!(present.has(c), set.binary_search(&c).is_ok(), "code {c:#x}");
        }
    }

    let Ok(row) = BlobRow::decode(data) else {
        return;
    };
    assert_eq!(
        row.encode(),
        data,
        "the decoder accepts only canonical rows"
    );
    let BlobRow::Trigrams(set) = &row else {
        return;
    };
    assert!(set.windows(2).all(|w| w[0] < w[1]), "sorted and distinct");
    assert!(set.iter().all(|&c| c < 1 << 24));
    let probe = Probe::new(probe_codes(set));
    let present = probe
        .blob(data)
        .expect("a row that decodes must probe")
        .expect("an indexed row");
    for c in probe_codes(set) {
        assert_eq!(present.has(c), set.binary_search(&c).is_ok(), "code {c:#x}");
    }
}

pub fn tree_trigrams_row(data: &[u8]) {
    // Any row parses or is rejected; a patch applies to a keyframe or is
    // rejected, and probes as it decodes.
    let empty = Bloom::default().encode();
    let codes: Vec<u32> = data
        .windows(3)
        .take(16)
        .map(|w| u32::from(w[0]) << 16 | u32::from(w[1]) << 8 | u32::from(w[2]))
        .collect();
    // A keyframe with some of the probed codes: patches on it both add and
    // remove at probed positions.
    let mut some = Bloom::default();
    codes.iter().step_by(2).for_each(|&c| some.insert(c));
    if let Ok(TreeRow::Patch(_)) = TreeRow::parse(data) {
        for keyframe in [empty.clone(), some.encode()] {
            if let Ok(Some(patched)) = Bloom::of_row(data, Some(&keyframe)) {
                let probe = Probe::new(codes.clone());
                let present = probe
                    .tree(data, Some(&keyframe))
                    .expect("a patch that applies must probe");
                for &c in &codes {
                    assert_eq!(present.has(c), patched.contains(c), "code {c:#x}");
                }
            }
        }
        return;
    }
    let Ok(bloom) = Bloom::decode(data) else {
        return;
    };
    // The same filter as a patch on a keyframe that has half the probed
    // codes (adds and removes), or those and all of this filter when the
    // input's length is even (removes only), decodes and probes the same.
    let mut keyframe = some.clone();
    if data.len().is_multiple_of(2) {
        keyframe.or_encoded(data).unwrap();
    }
    let key = keyframe.encode();
    let patch = bloom.patch_on(&leep_core::Hash([0; 32]), &keyframe);
    assert_eq!(
        Bloom::of_row(&patch, Some(&key)).unwrap().as_ref(),
        Some(&bloom)
    );
    // Either form is accepted, but the encoder is canonical and lossless.
    let enc = bloom.encode();
    let again = Bloom::decode(&enc).expect("re-encoded filter must decode");
    assert_eq!(again.encode(), enc);
    assert_eq!(again.set_bits(), bloom.set_bits());
    assert!(bloom.set_bits() <= BLOOM_BITS);

    let probe = Probe::new(codes.clone());
    let present = probe
        .tree(data, None)
        .expect("a row that decodes must probe");
    let patched = probe.tree(&patch, Some(&key)).unwrap();
    for c in codes {
        assert_eq!(present.has(c), bloom.contains(c), "code {c:#x}");
        assert_eq!(patched.has(c), bloom.contains(c), "patched code {c:#x}");
    }
    let mut merged = Bloom::default();
    merged.or_encoded(data).unwrap();
    merged.or_encoded(&enc).unwrap();
    assert_eq!(
        merged.encode(),
        enc,
        "OR-ing a filter with itself changes nothing"
    );
}

/// Blob bytes in, rows out: the encoders against the decoders.
pub fn trigram_codec(data: &[u8]) {
    let row = BlobRow::of(data);
    assert_eq!(BlobRow::decode(&row.encode()).unwrap(), row);

    let codes = extract(data);
    assert!(codes.windows(2).all(|w| w[0] < w[1]));
    if let BlobRow::Trigrams(set) = &row {
        assert_eq!(set, &codes);
    }
    let mut bloom = Bloom::default();
    for &c in &codes {
        bloom.insert(c);
    }
    assert!(
        codes.iter().all(|&c| bloom.contains(c)),
        "no false negatives"
    );
    let enc = bloom.encode();
    let back = Bloom::decode(&enc).unwrap();
    assert_eq!(back.encode(), enc);
    assert!(codes.iter().all(|&c| back.contains(c)));

    let probe = Probe::new(codes.iter().copied().take(32).collect());
    if let BlobRow::Trigrams(_) = &row {
        let p = probe.blob(&row.encode()).unwrap().unwrap();
        assert!(codes.iter().take(32).all(|&c| p.has(c)));
    }
    let p = probe.tree(&enc, None).unwrap();
    assert!(codes.iter().take(32).all(|&c| p.has(c)));
}

pub fn gc_rows(data: &[u8]) {
    let kinds = [
        gc::BLOB_CLAIM,
        gc::BLOB_CONDEMNED,
        gc::BLOB_RESCUE,
        gc::BLOB_DOOM,
    ];
    let Some((&k, value)) = data.split_first() else {
        return;
    };
    // Past the row kinds: the mark manifest and a mark segment (ADR 0103),
    // then the doom-seen row (ADR 0012, pruning).
    match k as usize % (kinds.len() + 3) {
        6 => {
            let decoded = gc::decode_seen(value);
            assert_eq!(
                decoded.is_some(),
                gc::decode_row(gc::BLOB_DOOM_SEEN, value).is_ok()
            );
            if let Some((epoch, at)) = decoded {
                assert_eq!(
                    &gc::seen_value(epoch, at)[..],
                    value,
                    "a decoded row is its bytes"
                );
            }
            return;
        }
        4 => {
            if let Ok(m) = leep_derive::gc_segments::Manifest::decode(value) {
                assert_eq!(&m.encode()[..], value, "a decoded manifest is its bytes");
            }
            return;
        }
        5 => {
            let addr = leep_core::Hash::of_blob(value);
            if let Ok(hashes) = leep_derive::gc_segments::decode_segment(&addr, value) {
                let at = leep_derive::gc_segments::SEGMENT_HEADER - 8;
                let nonce = u64::from_be_bytes(value[at..at + 8].try_into().unwrap());
                let (again, bytes) = leep_derive::gc_segments::encode_segment(&hashes, nonce);
                assert_eq!((again, &bytes[..]), (addr, value));
            }
            return;
        }
        _ => {}
    }
    let kind = kinds[k as usize % kinds.len()];
    let Ok((time, state)) = gc::decode_row(kind, value) else {
        return;
    };
    let mut again = time.to_be_bytes().to_vec();
    assert_eq!(state.is_some(), kind == gc::BLOB_DOOM);
    if let Some(s) = state {
        assert!(s <= 2);
        again.push(s);
    }
    assert_eq!(again, value, "a decoded row is exactly its canonical bytes");
}

pub fn skiplist_row(data: &[u8]) {
    let Ok(entries) = Skiplist::decode(data) else {
        return;
    };
    let mut again = Vec::new();
    for SkipEntry { id, generation } in &entries {
        again.extend_from_slice(id.0.as_bytes());
        again.extend_from_slice(&generation.to_be_bytes());
    }
    assert_eq!(again, data);
}

/// Derived segments (ADR 0104 to 0106): the manifest, and an index and data
/// blob pair of any family parsed without their address checks so
/// mutations reach the parsers. A pair that decodes re-encodes to a segment
/// holding the same values (those that decode as their kind), equal by the
/// column's own equality.
pub fn derived_segment(data: &[u8]) {
    use leep_derive::derived_segments::codec;
    let Some((&k, rest)) = data.split_first() else {
        return;
    };
    if k % 2 == 0 {
        if let Ok(m) = codec::Manifest::decode(rest) {
            assert_eq!(&m.encode()[..], rest, "a decoded manifest is its bytes");
        }
        return;
    }
    let Some((len, rest)) = rest.split_first_chunk::<2>() else {
        return;
    };
    let n = (u16::from_be_bytes(*len) as usize).min(rest.len());
    let (index, blob) = rest.split_at(n);
    let Ok((family, values)) = codec::read_unchecked(index, blob) else {
        return;
    };
    let fam = codec::family(family).expect("a decoded segment's family is known");
    let mut rows: std::collections::BTreeMap<leep_core::Hash, Vec<(u8, bytes::Bytes)>> =
        Default::default();
    for (key, col, v) in &values {
        rows.entry(*key).or_default().push((*col, v.clone()));
    }
    let seal: Vec<codec::SealRow> = rows
        .into_iter()
        .enumerate()
        .map(|(g, (key, values))| codec::SealRow {
            key,
            order: g as u64,
            values,
        })
        .collect();
    let Ok((enc, bad)) = codec::encode(family, &seal, 1) else {
        return;
    };
    let (again_family, again) =
        codec::read_unchecked(&enc.index.1, &enc.data.1).expect("re-encoded segment");
    assert_eq!(again_family, family);
    assert_eq!(again.len() + bad.len(), values.len());
    for (key, col, v) in again {
        let equal = fam.column(col).expect("a known column").equal;
        assert!(values
            .iter()
            .any(|(k, c, w)| *k == key && *c == col && equal.sealed_as(w, &v)));
    }
}

/// `squash-of-v1` and `squash-held-v1` rows (ADR 0129), by the first byte:
/// a row that decodes encodes back to a row that decodes to itself, and an
/// ordered `squash-held-v1` list stays ordered when a squash is added.
pub fn squash_rows(data: &[u8]) {
    use leep_core::squash_of::{SquashHeld, SquashOf};
    let Some((&k, value)) = data.split_first() else {
        return;
    };
    if k % 2 == 0 {
        if let Ok(row) = SquashOf::decode(value) {
            assert_eq!(SquashOf::decode(&row.encode()).unwrap(), row);
        }
        return;
    }
    let Ok(row) = SquashHeld::decode(value) else {
        return;
    };
    assert_eq!(SquashHeld::decode(&row.encode()).unwrap(), row);
    if !row.is_ordered() {
        return;
    }
    for id in row.squashes.iter().take(4) {
        assert!(
            row.with(*id).is_none(),
            "a listed squash is not added again"
        );
    }
    let new = leep_core::ChangesetId(leep_core::Hash::of_blob(value));
    if let Some(more) = row.with(new) {
        assert!(more.is_ordered());
        assert_eq!(more.squashes.len(), row.squashes.len() + 1);
    }
}
