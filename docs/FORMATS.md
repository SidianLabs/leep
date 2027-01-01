# Leep formats and compatibility

Anything listed here is persisted or sent over the wire. Changing it
carelessly corrupts history or breaks deployed clients, so every change goes
through the [`change-persistent-format`](../.claude/skills/change-persistent-format/SKILL.md)
skill.

## Hashing

- Algorithm: BLAKE3, 32 bytes. Hex is lowercase, 64 characters.
- Blob: `BLAKE3(raw file bytes)`, with no header.
- Object: `BLAKE3("leep:" ‖ kind ‖ 0x00 ‖ postcard(object))`, where `kind`
  carries a version suffix (`changeset-v1`, `tree-v1`). The prefix separates
  object kinds from each other, but not from blobs: the blob whose bytes are
  that preimage has the object's address. Since tree nodes share the
  `BlobStore` with blobs, blob writes refuse any bytes that start with
  `leep:` and contain a NUL (`leep_core::hash::is_object_preimage`) until the
  two are stored in separate namespaces (ADR 0041).

## Binary encoding

- `postcard` (serde), using `BTreeMap` for every map, so encoding is
  deterministic. **Field order and enum variant order are part of the
  format.** Reordering fields or variants changes every hash.
- Enums are externally tagged. postcard cannot decode internally tagged
  enums, so `#[serde(tag = ...)]` is banned on persisted types.
- `Hash` serializes as 32 raw bytes in binary formats and as hex in JSON.

## Persisted types (v1)

| Type | Kind tag | Where |
|---|---|---|
| `Changeset` | `changeset-v1` | `MetaStore.changesets.data`, as the canonical bytes or a zstd frame of them (ADR 0053, "Changeset rows" below) |
| `TreeNode` | `tree-v1` | `BlobStore`, keyed by `TreeNode::hash()` |
| derived `root_tree` | — | `MetaStore.derived`, value = 32 raw bytes. The tree it names may be unstored (ADR 0069): its root node absent and the tree derivable from the first parent's; a present root node has every node below it stored. No format changed for this |
| derived `generation` | — | `MetaStore.derived`, value = u64 (owned by leep-derive) |
| derived `signature-v1` | — | `MetaStore.derived`, key = `Hash::of_object("signature", changeset_id ‖ key_id)`, value = postcard `Signature { key_id: String, public_key: [u8; 32], sig: [u8; 64] }` (`leep_core::signature`) |
| derived `review-v1` | — | `MetaStore.derived`, key = `Hash::of_object("review", changeset_id ‖ reviewer name utf-8)`, value = postcard `Review { reviewer: String, verdict: Verdict, comment: String, timestamp: i64 }` (`leep_core::review`); `Verdict` is `Approve` (variant 0), `Reject` (variant 1) or `Withdrawn` (variant 2, ADR 0063; a policy reads it as no review) |
| derived `review-by-changeset-v1` | — | `MetaStore.derived`, key = first 16 bytes of the changeset id ‖ first 16 bytes of the review's `review-v1` key, value = postcard `ReviewRef { changeset: ChangesetId, reviewer: String, review: Hash, posted: Posted }` (`leep_core::review_index`, ADR 0128): that the reviewer's `review-v1` row of the changeset exists. `review` is `Hash::of_object("review-row", value)` of that row's value when this one was written; with another hash `posted` says nothing about the stored review. `Posted` is `Unknown` (variant 0), `Listed` (variant 1, a tokens-file entry) or `Signed { jti: String, expires: i64, ancestors: Vec<String> }` (variant 2, a signed token: a login's, with no ancestors, or a delegated identity's; at most 8 ancestors, root first, more do not decode). Written in the same declared write as the review, before it, and by `index-reviews` for older reviews. Not judged by: a decision reads only who reviewed |
| derived `review-by-changeset-complete-v1` | — | `MetaStore.derived`, one row, key = `Hash::of_object("review-index", "complete")`, value = postcard `Complete { orphans: Vec<Orphan { review_key: Hash, reviewer: String }> }`, at most 64 (more do not decode): every stored review has its `review-by-changeset-v1` row, but for the listed ones, whose changeset is not stored. Without it decisions look every reviewer up (ADR 0128). Written and removed by `index-reviews`; removed by `repair drop --kind review-by-changeset-v1` |
| derived `review-source-v1` | — | `MetaStore.derived`, key as `review-v1` is, value = postcard `ReviewSource { via: String, source: String, timestamp: i64 }` (`leep_core::review`): the token that posted a review and its `source` string (ADR 0063); written before the review it describes, replaced by a later direct post |
| derived `delegated-reviewer-v1` | — | `MetaStore.derived`, key = `Hash::of_object("delegated-reviewer", name)`, value = postcard `DelegatedReviewer { name: String, expires: i64, jti: String }` (`leep_core::review`): a delegated identity that posted a review with a token holding the `review` grant, that token's expiry and id (ADR 0119); a later post replaces it only with a later expiry, and it is removed once the token has been expired for a day |
| derived `delegated-reviewer-ancestors-v1` | — | `MetaStore.derived`, key = `Hash::of_object("delegated-reviewer-ancestors", jti)`, value = postcard `DelegatedAncestors { jti: String, expires: i64, ancestors: Vec<String> }` (`leep_core::review`): the ids of the signed tokens above the token `jti`, root first, at most 8 (more do not decode), which posted a review (ADR 0119); written before the `delegated-reviewer-v1` row naming that `jti`, never changed, removed once the token has been expired for a day, and absent when there are none or when an older server stored the review. Older servers ignore the kind |
| derived `created-by-v1` | — | `MetaStore.derived`, key = changeset id, value = postcard `CreatedBy { principal: String, timestamp: i64 }` (`leep_core::review_request`): the token that first stored the changeset and when, by the server's clock; written by `POST /v1/changesets` with authentication only in the store write that inserts the changeset, never for one already stored, never changed while the changeset is stored; a row left by a deleted changeset is replaced when the changeset is stored again (ADR 0086) |
| derived `check-v1` | — | `MetaStore.derived`, key = `Hash::of_object("check", changeset_id ‖ check name utf-8)`, value = postcard `Check { check: String, outcome: Outcome, by: String, url: String, summary: String, timestamp: i64 }` (`leep_core::check`); `Outcome` is `Pass` (variant 0) or `Fail` (variant 1), append only; the newest result of one check on one changeset, last write wins; `by` is the posting token, never a body field (ADR 0091) |
| derived `rebased-origin-v1` | — | `MetaStore.derived`, key = rebased copy id, value = 32 raw bytes (id it was rebased from); written by `Repo::rebase` |
| derived `squash-of-v1` | — | `MetaStore.derived`, key = squash id, value = postcard `SquashOf { tip: ChangesetId, holds: Vec<ChangesetId> }` (`leep_core::squash_of`): the review ref tip T whose tree the squash has, and T with its ancestors that the squash's parent lacks, newest first, then the ids in the rows of squashes among them (at most 1,000, T first); written only in the store write that first stores the squash, for a `POST /v1/changesets?squash_of=T` claim the server checked, and for the copy a land rebases it into; never for a changeset already stored, never changed while the changeset is stored, replaced with it when it is stored again after a delete; no backfill (ADR 0129) |
| derived `squash-looks-v1` | — | `MetaStore.derived`, key = squash id, value = postcard `SquashLooks { looks: Vec<[u8; 8]> }` (`leep_core::squash_of`): the look of each changeset the squash's `squash-of-v1` row holds, in that row's order; a look is the first 8 bytes of `Hash::of_object("changeset-look", postcard((author, timestamp, message)))`; written in the same store write as the `squash-of-v1` row, for a claim and for a land's copy of a squash (which takes the original's row), only when every look can be had (a squash of a squash takes the inner squash's looks); deleted with the squash by the sweep; a row whose length differs from the holds is damaged; written for older squashes by `leep-server index-squash-holds` where every look can still be had (ADR 0138) |
| derived `squash-held-v1` | — | `MetaStore.derived`, key = id of a changeset some squash holds, value = postcard `SquashHeld { squashes: Vec<ChangesetId> }` (`leep_core::squash_of`): every squash whose `squash-of-v1` row names the key, sorted by id, without repeats; an entry is added by compare-and-swap (`cas_derived_many`, 256 rows a call) before the squash's own store write, for a claim and for a land's copy, so an entry can name a squash that was never stored or was swept since (stale: readers and `verify` check the squash's row names the key, and skip it if not); never removed, not by gc either; built for older rows by `leep-server index-squash-holds` (ADR 0129, "Amendment (2026-12-19)") |
| derived `squash-held-complete-v1` | — | `MetaStore.derived`, one key `Hash::of_object("squash-held", "complete")`, value = `complete`: set by `leep-server index-squash-holds` once every `squash-of-v1` row has its `squash-held-v1` entries, taken away by `--undo`; while it is unset no squash row counts in a merge (ADR 0129) |
| derived `blob-claim-v1` | — | `MetaStore.derived`, key = blob hash, value = unix seconds as 8-byte big-endian `i64`; deleted by `gc condemn` once older than its grace plus fence (ADR 0012, "Pruning claims") |
| derived `blob-condemned-v1` | — | `MetaStore.derived`, key = blob hash, value = condemnation time, unix seconds as 8-byte big-endian `i64`, from the GC host's clock |
| derived `blob-rescue-v1` | — | `MetaStore.derived`, key = blob hash, value = the condemnation time the writer observed, 8-byte big-endian `i64` |
| derived `blob-doom-v1` | — | `MetaStore.derived`, key = blob hash, value = condemnation time (8-byte big-endian `i64`) then one state byte: 0 deleting, 1 abandoned, 2 deleted |
| derived `blob-doom-seen-v1` | — | `MetaStore.derived`, key = blob hash, value = the condemnation time the `deleted` doom answers (8-byte big-endian `i64`), then when a collect first saw that doom (its start time, unix seconds, 8-byte big-endian `i64`). Written by `gc collect` from the run after the delete (the run that deletes a blob drops any earlier one); a collect deletes a blob's condemnation, rescue, doom and doom-seen rows once the doom-seen time (for the standing condemnation) is 30 days old, never in the run that deleted it (ADR 0012). Older binaries ignore it |
| derived `gc-mark-v1` | — | `MetaStore.derived`, key = changeset id, tree node hash or blob hash, value = the single byte `0x01` (a present row counts whatever it reads, ADR 0033). Written by GC marks in post-order before ADR 0103, so a row exists only after the rows of everything below it; never written since. Read as marks only while the mark manifest says the rows are not retired; deleted by `gc --retire-mark-rows` after the store feature `gc-mark-segments` is recorded (ADR 0103) |
| derived `gc-mark-segments-v1` | — | `MetaStore.derived`, one row, key = 32 zero bytes: the manifest of GC mark segments (ADR 0103). Bytes: version `0x01`; flags (bit 0 `rows_retired`: the segments are closed without the `gc-mark-v1` rows, which no longer count; other bits zero); `u32` live count, then per live segment its address (32 bytes) and mark count (`u64`), oldest first; `u32` retired count, then the retired segments' addresses (at most 1,024, oldest first); then the BLAKE3 of everything before (32 bytes). Integers big-endian. Replaced whole by each write, a compare-and-swap from the bytes the writer read; a row that does not decode means "trust no record" |
| blob store blob, GC mark segment | — | bytes = `leep:gc-mark-segment-v1` and a NUL (the object preimage prefix, so uploads cannot write it, ADR 0041), version `0x01`, an 8-byte nonce (any value; it makes every write a new object), then marked hashes (changeset ids, tree node hashes, blob hashes), 32 bytes each, strictly ascending; address = `Hash::of_blob(bytes)` (equal to `Hash::of_object("gc-mark-segment-v1", <bytes after the prefix>)`). To the blob store an ordinary blob: packed, delta-compressed, backed up. Immutable. Every prefix of the manifest's live list is closed: each mark's tree nodes and blobs below it, and a changeset mark's contents and root tree, are marked in that prefix (or, while not retired, by `gc-mark-v1` rows) (ADR 0103) |
| derived `cs-condemned-v1` | — | `MetaStore.derived`, key = changeset id, value = condemnation time, unix seconds as 8-byte big-endian `i64`, from the sweep host's clock (ADR 0059) |
| derived `cs-rescue-v1` | — | `MetaStore.derived`, key = changeset id, value = the condemnation time the writer observed, 8-byte big-endian `i64` |
| derived `cs-doom-v1` | — | `MetaStore.derived`, key = changeset id, value = condemnation time (8-byte big-endian `i64`) then one state byte: 0 deleting, 1 abandoned, 2 deleted |
| derived `gc-fence-active-v1` | — | `MetaStore.derived`, one row, key = 32 zero bytes, value = unix seconds the current changeset condemnation round began, 8-byte big-endian `i64`, or 0 when none is under way |
| derived `cs-tombstone-v1` | — | `MetaStore.derived`, key = id of a changeset the sweep deleted, value = deletion time (8-byte big-endian `i64`, the sweep host's clock), then the changeset's root tree hash (32 bytes) when it had a `root_tree` row. Written before the delete, dropped after `--tombstone-retention`; blob GC keeps the root trees of those within `--backup-fence` (ADR 0059 section 11) |
| derived `cs-reach-v1` | — | `MetaStore.derived`, key = changeset id, value = the single byte `0x01` (a present row counts whatever it reads): a ref or ref log entry reaches the changeset, and every parent has a row. Written parents first (ADR 0059). One more row, key = 32 zero bytes, holds the `seq` of the newest ref log entry the rows cover (8-byte big-endian) |
| derived `blob-trigrams-v2` | — | `MetaStore.derived`, key = blob hash, value = see "Code search index" below (ADR 0102); deleted by the search row retention once no ref head has held the blob for `--search-retention`. The value may instead be held by a live derived segment (column 1 of family `content-v1`, ADR 0106), and the row deleted; a row wins over a segment |
| derived `blob-trigrams-keyframe-v2` | — | `MetaStore.derived`, key = blob hash, value = that blob's whole trigram set as in `blob-trigrams-v2` (`0x01` then the codes); only ever written with that one encoding, before any patch on it, and never deleted but by `repair drop --kind blob-trigrams-v2` (ADR 0102) or once a live derived segment holds it (column 2 of family `content-v1`, ADR 0106); a segment value is left out once no stored patch has named it for `--derived-segments-expire-after` and it has no row (ADR 0109), so a patch's keyframe may be missing, and the patch then reads as not stored |
| retired `blob-trigrams-v1` | — | the same key, value = a whole row (`0x00 0x01`, `0x00 0x02` or `0x01` then the codes, the encodings `blob-trigrams-v2` keeps for whole rows); written by servers before ADR 0102; read by current servers only where a blob has no `blob-trigrams-v2` row, never written; deleted by retention like v2 rows and removed with `repair drop --kind blob-trigrams-v1` |
| derived `tree-trigrams-v2` | — | `MetaStore.derived`, key = tree node hash (`TreeNode::hash()`), value = see "Code search index" below (ADR 0094). The value may instead be held by a live derived segment (column 3 of family `content-v1`, ADR 0106), and the row deleted. A filter no head in the search retention window holds is removed, row and values, parents before children, so a stored filter always means its subtree's filters are stored (ADR 0109) |
| derived `tree-trigrams-keyframe-v2` | — | `MetaStore.derived`, key = tree node hash, value = the whole filter of that directory, dense or sparse as in `tree-trigrams-v2`; only ever written with that one encoding, before any patch on it (ADR 0094). The value may instead be held by a live derived segment (column 4 of family `content-v1`, ADR 0106), and the row deleted; a segment value is left out as a blob keyframe's is (ADR 0109) |
| retired `tree-trigrams-v1` | — | the same key, value = a whole filter, dense or sparse; written by servers before ADR 0094; never read by current servers; removed with `repair drop --kind tree-trigrams-v1` |
| derived `history-tree-v4` | — | `MetaStore.derived`, key = changeset id, value = part 0 of the changeset's history pack (ADR 0045): the history nodes its derivation wrote, and its root node's address. The value may instead be held by a live derived segment (column 2 of family `changeset-v1`, ADR 0104), and the row deleted; a row wins over a segment |
| derived `skiplist` | — | `MetaStore.derived`, key = changeset id, value = first-parent ancestors at distances 1, 2, 4, ...: per entry its id (32 bytes) and generation (8-byte big-endian), generations strictly descending; empty for a root. The value may instead be held by a live derived segment (column 1 of family `changeset-v1`, ADR 0104), and the row deleted; a row wins over a segment |
| derived `generation`, `last_merge-v1`, `root_tree`, `log-filter-v1` | — | Their values (FORMATS of each kind unchanged) may instead be held by a live derived segment of family `changeset-v2` (columns 1, 2, 3 and 4, ADR 0105), and the row deleted; a row wins over a segment |
| derived `derived-segments-v1` | — | `MetaStore.derived`, one row per family, key = `Hash::of_object("derived-segment-family", <family name>)` (`changeset-v1`, `changeset-v2`, `content-v1`): the manifest of a family's derived segments (ADR 0104 to 0106). Bytes: version `0x01`; flags `0x00`; family (`0x01` = `changeset-v1`, `0x02` = `changeset-v2`, `0x03` = `content-v1`; a manifest of another family under a family's key is damage; a row whose checksum holds but whose version, flags or family are unknown was written by a newer binary: never damage, never replaced); `u64` sequence (each write the previous plus one, or the writer's clock in microseconds if more; readers never apply a lower one than they hold); `u32` live count, then per live segment, oldest first: index blob address (32 bytes), data blob address (32), keys (`u32`), column mask (`u64`, bit `c` for column `c`; readers use only those), data blob bytes (`u32`); `u32` retired count, then the addresses of retired segments' blobs (at most 2,048, oldest first); then the BLAKE3 of everything before (32 bytes). Integers big-endian. Replaced whole by each write, a compare-and-swap from the bytes the writer read; a row that does not decode means "no segment is read" |
| blob store blob, derived segment index | — | bytes = `leep:derived-segment-index-v1` and a NUL (an object preimage prefix, so uploads cannot write it, ADR 0041), version `0x01`, an 8-byte nonce (the same in its data blob; any value), then varints unless stated: family (`1` = `changeset-v1`, `2` = `changeset-v2`, `3` = `content-v1`), key count `n`, the `n` keys (32 bytes each, strictly ascending), each key's ordinal (a permutation of `0..n`), column count, and per column in ascending order: its number (below 64; in `changeset-v1` only a known one, while in `changeset-v2` and `content-v1` a reader ignores a number it does not know and does not parse its blocks, ADR 0105), a presence bitmap of `ceil(n/8)` bytes (bit `o % 8` of byte `o / 8`, least significant first, set when ordinal `o` has a value; bits past `n` zero), block count, and per block its first ordinal (strictly ascending, each a present ordinal, the first the first present one), offset and length in the data blob, and uncompressed length (at most 16 MiB); then the data blob's address (32 bytes) and length. Address = `Hash::of_blob(bytes)`. Immutable (ADR 0104) |
| blob store blob, derived segment data | — | bytes = `leep:derived-segment-data-v1` and a NUL, version `0x01`, the index's nonce (8 bytes), a varint count of external ids and the ids (32 bytes each), then the blocks: each a zstd frame of the rows of one column for the present ordinals from its first up to the next block's first, each row `varint length` then its bytes. Rows by column: 1 (`skiplist`): entry count, the entries' id references, the first generation, then each next generation as the previous minus it (at least 1); 2 (`history-tree-v4`): the part's id table length, its id references, then part 0's bytes after the table, verbatim (the 8-byte checksum is left out and computed again on read, and the value given back uncompressed, encoding `0`). Family `changeset-v2` (ADR 0105): 1 (`generation`) and 2 (`last_merge-v1`): the eight big-endian bytes; 3 (`root_tree`): the 32 bytes; 4 (`log-filter-v1`): the row verbatim (a writer seals only a row that decodes and is its own canonical encoding; a reader takes the bytes without parsing them) (no id references in this family's rows so far). Family `content-v1` (ADR 0106; keys are blob and tree node hashes): 1 (`blob-trigrams-v2`), 2 (`blob-trigrams-keyframe-v2`), 3 (`tree-trigrams-v2`) and 4 (`tree-trigrams-keyframe-v2`): the row verbatim (a writer seals only a row that parses as its kind: a whole row that decodes, a patch whose two lists decode, a keyframe that is a whole set or filter; a reader takes the bytes as they are, and search reads them as rows). Keys are ordered by generation in both changeset families; in `content-v1` by a depth-first walk of the heads' trees (a directory, its files, then its subdirectories), keys no head reaches last. An id reference is a varint `r`: even, the key at ordinal `own - 1 - r/2`; odd, external id `r >> 1`; never the row's own key. Address = `Hash::of_blob(bytes)`. Immutable (ADR 0104) |
| history pack part | `history-node-v4` | `MetaStore.derived` (kind `history-node-v4`), key = `Hash::of_object("history-node-v4", changeset id ‖ part as u32 LE)`, value = part 1 and up of a pack that did not fit in one |
| derived `log-filter-v1` | — | `MetaStore.derived`, key = changeset id, value = see "Log filter index" below (ADR 0047) |
| derived `log-filter-name-v1` | — | `MetaStore.derived`, key = `Hash::of_object("log-filter-name-v1", fingerprint as 8 bytes big-endian)`, value = the author's name, lower-cased (`str::to_lowercase`), UTF-8 |
| retired `history-tree-v1`, `history-node-v1` | — | written by servers before ADR 0027; never read by current servers; removed with `repair drop --kind history-tree-v1` |
| retired `history-tree-v2`, `history-node-v2` | — | written by servers from ADR 0027 to ADR 0037; never read by current servers; removed with `repair drop --kind history-tree-v2` |
| retired `history-tree-v3`, `history-node-v3` | — | written by servers from ADR 0037 to ADR 0045 (one content-addressed postcard row per node, chunk, list or patch, keyed by `Hash::of_object("history-node-v3", bytes)`); never read by current servers; removed with `repair drop --kind history-tree-v3` |
| derived `blame-v3` | — | `MetaStore.derived`, key = `Hash::of_object("blame", changeset id ‖ path bytes)`, value = postcard `(RepoPath, Vec<BlameLine>)`: a complete blame following renames and merged branches (ADR 0065), written for the blamed changeset and its newest changer, at the starts of walks below merges and renames, and as checkpoints every 256 versions of a long replay (ADR 0078) |
| retired `blame-v2` | — | the same key and encoding, but a walk could credit lines to a merged branch's changesets that never had them; never read by current servers; removed with `repair drop --kind blame-v2` |
| retired `blame` | — | the same key and encoding, credited over first parents only; written by servers before ADR 0065; never read by current servers; removed with `repair drop --kind blame` |
| derived `git-blob-v1` | — | `MetaStore.derived`, key = blob hash, value = the 20-byte sha1 git gives the blob (ADR 0090) |
| derived `git-tree-v1` | — | `MetaStore.derived`, key = tree node hash (`TreeNode::hash()`), value = the 20-byte sha1 of the node's git tree: one entry per file (`100644`, `100755` or `120000` by `FileKind`, the blob's `git-blob-v1` id) and per directory (`40000`, its `git-tree-v1` id) whose tree is not git's empty tree, in git's order |
| derived `git-commit-v1` | — | `MetaStore.derived`, key = changeset id, value = the 20-byte sha1 of the changeset's git commit: `leep_gitobj::commit_for` of the changeset, its root tree's `git-tree-v1` id, its parents' `git-commit-v1` ids and the store's `git-style-v1` |
| derived `git-oid-v1` | — | `MetaStore.derived`, key = `Hash::of_object("git-oid", sha1 bytes)`, value = one kind byte (1 blob, 2 tree, 3 commit) then the 32-byte Leep hash (blob hash, tree node hash, changeset id) |
| derived `git-style-v1` | — | `MetaStore.derived`, one row, key = `Hash::of_object("git-style", "")`, value = UTF-8 `plain` or `trailer`, optionally followed by `+provenance`; written once |
| other derived kinds | — | owned and versioned by `leep-derive` |

## Integrity on read

Content-addressed data is verified when read: `Repo::read_tree` hashes the
stored bytes and compares them with the key, the SQL backends decode a
changeset (decompressing a compressed row first) and compare its id with its
row key, and a history pack's part is
checked against its checksum, which covers its writer and number. A
mismatch is `Error::Storage`. File blobs and the other derived kinds are not
verified (ADR 0021 lists which).

## Versioning rules

1. **Never change v1 types in place.** That includes field order, variant
   order, added fields and serde attributes. Make a new version (`-v2`) with
   its own kind tag, and keep the v1 decoder forever.
2. Derived data is disposable. To change a derived kind's encoding, rename the
   kind (`blame` → `blame-v2`). Old rows are ignored and can be garbage
   collected later.
3. `extra` is how history gets new metadata without changing the format. Use
   namespaced keys (`agent.*`, `leep.*`, `review.*`).
4. HTTP API: `/v1` endpoints only grow, by adding endpoints or optional
   fields with `#[serde(default)]`. Removing or renaming anything requires
   `/v2`, served alongside v1.
5. SQL schemas migrate forward only, by numbered migrations in
   `leep-meta/migrations/` (ADR 0023). A schema change is a new migration for
   both backends plus a test fixture of the previous schema; an applied
   migration is never edited (its checksum is checked at startup).

## Signatures (no change to `Changeset`)

ADR 0010. A signature cannot be stored in the changeset it signs, so
`Changeset` and the changeset id are unchanged. The signed message is
`b"leep-changeset-signature-v1\0" ‖ changeset_id` (28 + 32 bytes, the id as
raw bytes), Ed25519. The key id is the first 16 hex characters of
`BLAKE3(public key bytes)`; a public key is written `ed25519:<64 hex>` and a
signature as 128 hex digits in the API. Two derived kinds hold the data (see
the table above); the `signature-v1` key hashes the changeset id bytes
followed by the ASCII key id, with object kind `signature`. Changing the
message prefix, the key id derivation or the `Signature` field order requires
a `-v2` kind, because stored rows would stop verifying. The API additions
(`/v1/changesets/{id}/signatures`) only add endpoints and types.

The server's signing keys file is `{"keys":[{"name","public_key"}]}`; unknown
fields are rejected.

## Reviews and owners (no change to `Changeset`)

ADR 0011. A review is an attestation stored beside the changeset it is about,
so `Changeset` and the changeset id are unchanged. The `review-v1` row is
overwritten by the same reviewer, so a verdict can change; the reviewer in the
value is the token name of the authenticated caller. Changing the `Review`
field order, the `Verdict` variant order or the key derivation requires a
`-v2` kind. JSON uses `"approve"` / `"reject"` / `"withdrawn"`; `Withdrawn`
was appended last (ADR 0063), so rows written before it decode unchanged, and
an older server answers 400 to it. The API additions
(`/v1/changesets/{id}/reviews`, `/v1/changesets/{id}/review-status`) only add
endpoints and types. `POST .../reviews` gained optional `reviewer` and `source`
(403 unless the token has `"review_for": true`), and each `GET .../reviews`
entry gained optional `source` and `via`. An approve or reject by the
changeset's recorded creator (`created-by-v1`, through rebases), its ancestor
or its descendant identity (ADR 0112: a delegated identity is named
`<parent>/<name>`), and by its sibling when the policy's `lineage.siblings`
is set, is refused 403 `review_lineage` with a message ending
`(review lineage rule: self|ancestor|descendant|sibling)`; nothing is
stored. A withdrawal is never refused. `POST /v1/review-requests` refuses a
`reviewers` entry of that lineage the same way, and leaves such owners out
of its default reviewers.

**`OWNERS` file** (any directory of the tree; a regular or executable file,
symlinks are ignored; at most 1 MiB): one owner name per line, where a name is
a token name from the server's tokens file; `#` starts a comment (so names
cannot contain `#`); blank lines are ignored; a line that is exactly
`noparent` stops inheritance from ancestor directories. Names keep inner
spaces and are trimmed at both ends. The owners of a path are the union of
the files in its directory and every ancestor up to the first `noparent`
(that file's own names included) or the root. Invalid UTF-8 is read lossily.
Owners are always read from the head of the ref being landed on. No file
covering a path (or no names in the covering files) means no owners: any one
approval from any principal satisfies the path.
A line that is exactly `carry identical` or `carry merged` (ADR 0092) is a
directive, not a name: on the same walk (`noparent`'s file included),
`carry identical` in any file, else the nearest `carry merged`, decides
whether verdicts carry to a
re-committed change of a path only when it is identical; both lines in one
file mean `carry identical`. Any other line whose first word is `carry`
in any case (`Carry identical` included) is neither a name nor a
directive, and a review-protected land writing one is refused (422). An
ownerless `noparent` file such as `noparent` + `carry merged` makes its
directory approvable by anyone, so the parent's owners approving it
approve an unbounded delegation. Older servers read either line as an owner
name nobody has (in a file with no other names, nobody can approve the
directory there), so upgrade servers before writing them.

**Review policy file** (`--review-policy-file`, JSON, unknown fields are
rejected, every field optional):

```json
{ "refs": ["main"],
  "auto_approve": ["comment_only", "whitespace_only", "docs_only"],
  "docs_globs": ["**/*.md", "docs/**"],
  "identical_only_globs": ["**/Cargo.lock"],
  "lineage": { "siblings": false } }
```
`refs` are refs that require review (added to `--require-review`);
`auto_approve` names the rules that approve a path without a human;
`docs_globs` (required by `docs_only`, rejected without it) are `globset`
patterns with `*` limited to one path level. The comment languages are
selected by file extension (case-insensitive).
`identical_only_globs` (ADR 0092, needs no auto rule) are patterns of the
same kind naming paths whose verdicts carry only to identical changes; an
older server refuses a file with the key (at startup, or keeps its old
config on reload).
`lineage.siblings` (ADR 0112, default false) also refuses verdicts from
identities with the same parent as the changeset's creator; the creator, its
ancestors and descendants are always refused. An older server refuses a file
with the key.

## Code search index (new derived kinds, no other format change)

ADR 0014, ADR 0094, ADR 0102. Four kinds: the keyframes
(`tree-trigrams-keyframe-v2`, `blob-trigrams-keyframe-v2`) are pure
functions of content-addressed input, and a `tree-trigrams-v2` or
`blob-trigrams-v2` row may also depend on the row its predecessor had when
it was derived. Only the search row retention deletes rows, and only
`blob-trigrams-v2` (and retired `blob-trigrams-v1`) rows of blobs no ref
head has held for `--search-retention`; a row is derived again when a search
needs it. Golden bytes are asserted in `leep-derive` (`blob_row_golden_bytes`,
`blob_v2_row_golden_bytes`, `bloom_positions_are_frozen`,
`tree_row_golden_bytes`, `keyframe_rule`, `blob_keyframe_rule`); any change to
an encoding, a constant below or the definition of "text" is a new kind
name.

A *trigram* is three consecutive bytes `b0 b1 b2`, coded `b0<<16 | b1<<8 | b2`
(24 bits). A blob is *indexed* iff it is at most 1 048 576 bytes, contains no
NUL byte and is valid UTF-8. The empty blob is indexed with an empty set. Symlink
entries are never indexed or searched.

**`blob-trigrams-v2`** value, by first byte (the first three are the retired
`blob-trigrams-v1` encoding, byte for byte, so a v1 row reads as a whole v2
row):
- `0x00 0x01`: not indexed, binary (NUL or invalid UTF-8);
- `0x00 0x02`: not indexed, over the size cap (recorded without reading the blob);
- `0x01` then the sorted, deduplicated trigram codes of the blob as LEB128 varints
  of the deltas, the first relative to zero. Delta 0 after the first value, a
  non-minimal varint, a value of 2^24 or more, and a trailing partial varint are
  invalid.
- `0x02` *patch*: then the 32-byte hash of a blob `K`, a varint `n`, `n` bytes
  of added codes and, to the end of the row, removed codes, both lists
  strictly increasing delta varints as above (each below 2^24). The set is
  that of the `blob-trigrams-keyframe-v2` row of `K`, which must start with
  `0x01`, with the removed codes taken out and the added ones put in. Every
  removed code must be in the keyframe's set and every added one not. A patch
  on its own blob with both lists empty (`n` = 0) starts a new keyframe.

A blob's *predecessor* is the file at the same path in the predecessor of
its directory (the directory's predecessor as for `tree-trigrams-v2` below),
when that is a different, non-symlink blob. A blob without one, not
indexed, or derived by a search or a bounded query, is stored whole. With
one whose row is a patch on `K`, it is stored as a patch on `K` if `p < w`
and `p² <= 128 × w`, `p` being the patch's length and `w` the length of its
own whole (`0x01`) row. With one whose row is whole and indexed, the same
rule decides a patch on the predecessor, whose `blob-trigrams-keyframe-v2`
row (its whole row, `0x01` then the codes) is written first. Otherwise, a
whole row of at least 128 bytes starts a new keyframe (its whole row as its
`blob-trigrams-keyframe-v2` row, written first, and the empty patch on
itself) and a shorter one is stored whole. Two derivations from different
predecessors may store different rows for one blob; both stand for the same
set, which is what `verify` compares.

**`blob-trigrams-keyframe-v2`** value: `0x01` then the codes, as above: the
blob's whole set, never "not indexed".

**`tree-trigrams-v2`** value: a bloom filter of 2^19 bits with 3 hash functions
over the trigram codes of all indexed blobs below the directory (recursively;
filters of subdirectories are OR-ed in). Bit positions of a code `c`: let `z` be
splitmix64 of `c` (`z = c + 0x9E3779B97F4A7C15; z = (z ^ z>>30) * 0xBF58476D1CE4E5B9;
z = (z ^ z>>27) * 0x94D049BB133111EB; z ^= z>>31`, wrapping 64-bit),
`h1 = z mod 2^32`, `h2 = (z >> 32) | 1`, and position `i` (0, 1, 2) is
`(h1 + i*h2 mod 2^32) mod 2^19`. The row is either
- `0x01` then exactly 65 536 bytes, bit `p` at byte `p/8`, bit `p%8`
  (least significant first); or
- `0x02` then the sorted set bit positions as delta varints as above (the first
  relative to zero, each below 2^19), used when it is shorter than the dense form.
- `0x03` alone: *saturated*, more than 2^17 bits are set. The bits are not
  stored; a search admits every query here. Whenever more than 2^17 bits are
  set the row is `0x03`, so every ancestor of a saturated directory is
  saturated too;
- `0x04` *patch*: then the 32-byte hash of a tree `K`, a varint `n`, `n` bytes
  of added positions and, to the end of the row, removed positions, both
  lists as delta varints as above (each below 2^19). The filter is that of
  the `tree-trigrams-keyframe-v2` row of `K`, which must be `0x01` or `0x02`,
  with the removed positions cleared and the added ones set. Every removed
  position must be set in the keyframe and every added one clear. A patch on
  its own tree with both lists empty (`n` = 0) starts a new keyframe.

The dense and sparse encoder is canonical (sparse iff strictly shorter), but
readers accept either form for any filter. An empty directory is `0x02`. A
directory without a predecessor (the same path in its revision's first
parent's tree, or in the nearest of the next 8 first-parent ancestors whose
tree has a row) is stored whole or saturated. With one whose row is a patch
on `K`, it is stored as a patch on `K` if `p² <= 512 × w`, `p` being the
patch's length and `w` the length of the directory's own dense or sparse
encoding. With one whose row is whole (`0x01` or `0x02`), the same rule
decides a patch on the predecessor, whose `tree-trigrams-keyframe-v2` row,
its filter's dense or sparse encoding, is written first. Otherwise it
starts a new keyframe: its whole filter as its `tree-trigrams-keyframe-v2`
row, written first, and the empty patch on itself. A saturated predecessor gives a whole
row. Two derivations from different predecessors may store different rows
for one tree; both stand for the same filter, which is what `verify`
compares.

**`tree-trigrams-keyframe-v2`** value: `0x01` or `0x02` as above, the
directory's whole filter, never saturated.

The rows are lazily derived. A search over `path` derives only the subtree.
A search reads a blob's `blob-trigrams-v2` row and, for a patch, its keyframe;
for a blob without a v2 row it reads the `blob-trigrams-v1` row if the store
holds any v1 rows (counted at most every 10 minutes per process).

The `/v1/search/{rev}` endpoint only adds an endpoint and types (`SearchResponse`,
`SearchMatch`, `SearchRange`, `SearchStats`), all with `#[serde(default)]` fields.
Ranges are byte offsets into the returned (possibly cut) `line`.
## Log filter index (new derived kinds, no change to `Changeset`)

ADR 0047. Golden values are asserted in `leep-derive`
(`golden_fingerprints_and_bytes`); any change to the fingerprint, the values
indexed, the caps or the encoding is a new kind name (`-v2`).

A *fingerprint* is a `u64`: take `h = Hash::of_object("log-filter-fp", c ‖
p₁ ‖ 0x00 ‖ p₂ ‖ 0x00 …)` with `c` the class as one byte, read its first 8
bytes big-endian as `v`, and the fingerprint is `(v >> 2) | (c << 62)`.
Classes: 0 author (`p₁` = the author lower-cased with `str::to_lowercase`),
1 `extra` key present (`p₁` = key), 2 `extra` key with value (`p₁` = key,
`p₂` = value), for the keys `agent.model` and `agent.session` only.

A changeset's *depth* is 0 for a root, else its first parent's depth + 1.
It has `tz(depth) + 1` *levels* (`tz` = trailing zero bits; a root has 1).
Level 0 holds the fingerprints of the changeset and, at a merge, of what
each other parent brings (the changesets they reach and the first parent
does not); level `j` is level `j - 1` united with level `j - 1` of the
first-parent ancestor `2^(j-1)` steps up. A class of more than 65,536
fingerprints in one level is dropped from it and flagged. A merge whose
walk (ADR 0051) visits more than 200,000 changesets instead stores, besides
its own values, the union of the levels down each other parent's
first-parent chain to that parent's stop (a superset). A merge's *stop* per
other parent is the first changeset on that parent's first-parent chain
that the first parent reaches; past the walk's budget, any changeset on that
chain the first parent reaches, or none.

**`log-filter-v1`** value: LEB128 varint depth, varint generation of the
nearest merge on the first-parent chain (the changeset included; 0 if none),
varint level count (must be `tz(depth) + 1`), then per level: one byte of
overflow flags (bit `c` set: class `c` overflowed and has no fingerprints
here), a varint count, and the fingerprints ascending, as varint deltas, the
first relative to zero (a zero delta after the first is invalid). Then a
varint count of stops, one per parent after the first, each a byte 0 (none)
or 1 followed by the stop's varint generation and 32-byte id. No trailing
bytes.

## Path-history index (new derived kinds, no change to `Changeset`)

ADR 0013, stored in chunks since ADR 0027, as patches since ADR 0037 and in
one pack per changeset since ADR 0045. The logical node is
`leep_derive::derived::HistoryNode { entries: BTreeMap<String, HistoryEntry> }`,
keyed by single path components. `HistoryEntry` is
`Leaf { changed: Vec<ChangesetId> }` or
`Tree { changed: Vec<ChangesetId>, node: NodeRef }`. `changed` is a sorted
(by id bytes), deduplicated set of changeset ids; `node` is where the
children's node is stored. The meaning of `changed` (the maximal changesets
whose entry at the path differs from their first parent's; merges take the
union of parents' sets for paths they leave as in `parents[0]`) is part of
the format. Entries of deleted paths are kept.

**Stored nodes.** A node is stored as one `StoredHistoryNode`, or as a chunk
list and chunks:

- `Flat(HistoryNode)`: the whole node. Used for nodes of at most 64 entries,
  and for every chunk. The empty node is never stored; its address
  `NodeRef::EMPTY` (the zero changeset id, part 0, index 0) is always
  present.
- `Split(Vec<ChunkRef>)`, `ChunkRef { first, node }`: a node of more than 64
  entries, cut into runs of entries in name order. A chunk ends after an
  entry whose name `n` has `Hash::of_object("history-chunk-boundary", n)`
  with its first byte's low 5 bits zero (about one name in 32), or when it
  reaches 128 entries, or at the last entry.
- `Patch { base, over }`: the `Flat` node `base` with the entries of `over`
  added or replaced.
- `SplitPatch { base, refs }`: the `Split` node `base` with the chunk whose
  first name is each key set (`Some`) or removed (`None`).

A patch's `base` must be a keyframe (`Flat` or `Split`) of its shape, never
another patch. For each whole node, chunk and chunk list that changed, with
`K` the keyframe of its predecessor (the first parent's version of the same
node; for a chunk, the predecessor's chunk whose range holds its first
name), the stored node is:

- `K` itself, if the content equals `K`, and the predecessor itself if the
  content equals it;
- otherwise a patch on `K` of the entries (or refs) that differ, if every
  name of `K` is still present and `p² <= 96 × w`, where `p` and `w` are
  `history_pack::cost` of the patch and of the whole node (the bytes each
  takes encoded as below, in a part of its own with its own id table: 32
  bytes per distinct id other than the writer's, and three per reference to
  a node of the same pack);
- otherwise the whole node, a new keyframe.

Unchanged chunks keep their address.

**Addresses.** A node's address is a `NodeRef { cs, part, idx }`: node `idx`
of part `part` of the pack written by changeset `cs`'s derivation.

**Packs.** A changeset's derivation writes every node it creates into its
pack, children before the nodes that name them, and cuts the sequence into
parts: a node goes into the current part unless the part already holds a
node and would then exceed 16,384 bytes (counting its node bytes and id
table, before compression); then a new part starts. Parts are numbered from
the last one cut, which holds the root and is part 0: the changeset's
`history-tree-v4` value. Parts 1 and up are `history-node-v4` rows. A
changeset whose history equals its first parent's has a part 0 with no
nodes, naming that root.

**A part** is

```
checksum (8 bytes) | encoding (1 byte) | rest
```

`checksum` is the first 8 bytes of
`Hash::of_object("history-node-v4", cs ‖ part as u32 LE ‖ rest)`, with
`rest` uncompressed. `encoding` 0 means `rest` follows as is; 1 means a
varint of its length and then a zstd frame of it (written at level 3, when
shorter). Two copies of a part are the same part when their checksums and
uncompressed `rest` are equal; their compressed bytes may differ between
zstd versions. `rest` is, with varints in LEB128:

```
[parts 1 and up: cs (32 bytes) | part (varint)]
table length (varint) | table ids (32 bytes each)
[part 0: root (node reference)]
node count (varint) | each node's length in bytes (varint) | nodes
```

The table holds the changeset ids the part names other than its writer `cs`.
An **id** is a varint: 0 for `cs`, `i` for the table's `i`-th id (from 1). A
**node reference** is an id, then a part and an index (varints). For the
writer's own pack the part is counted from the part holding the reference
(the referenced part's number minus this one's), and for another pack it is
the part's number.

A **name** is front-coded against the previous one (or the empty string):
the length of the prefix they share (varint), the length of the rest
(varint), the rest. An **entry** after its name is `(ids << 1) | tree`
(varint, `tree` 1 for `Tree`), the ids of `changed`, and for `Tree` the node
reference. Nodes are a tag and a body:

- `0` `Flat`: entry count, then each entry's name and entry.
- `1` `Split`: chunk count, then each chunk's first name and node reference.
- `2` `Patch`: the base's node reference, the count of `over`, then each
  entry of `over`, in name order: a varint `d` and the entry. `d >= 1` names
  the keyframe's entry at position `prev + d` (positions from 0, `prev`
  starting at -1 and set to each position named); `d = 0` is followed by a
  name the keyframe lacks, front-coded against the previous such name.
- `3` `SplitPatch`: the base's node reference, the count of changes, then
  each change, in first-name order: its first name as for `Patch` (a step
  over the keyframe list's chunks, or 0 and a new name), then 0 (removed) or
  1 and the chunk's node reference. The first name of the chunk after each
  set chunk is not stored; readers take it from the patched list.

Example: the pack of changeset `w` with one node holding `a` (a file last
changed by `w` itself) and `ab` (a directory last changed by changeset `c`,
whose node is node 3 of part 2 of `c`'s pack). Its part 0 is stored
uncompressed (`encoding` 0) with this `rest`:

```
01 <32 bytes c> | 00 00 00 | 01 0f | 00 02 | 00 01 61 02 00 | 01 01 62 03 01 01 02 03
```

(one table id; root: this pack, part 0, node 0; one node of 15 bytes; `Flat`,
two entries; `a`, one id, leaf, the writer; prefix `a` plus `b`, one id,
tree, table id 1, node at table id 1, part 2, node 3.)

Readers check each part's checksum, that a part after the first names its
own writer and number, that each node is exactly its length, that each
chunk starts with its `first` and ends before the next chunk's `first`, and
that a patch fits its keyframe; damage is an error, not a wrong answer. A
node index past a part's nodes is a missing node. The golden bytes, the
boundary choice and the patch rule are asserted in `leep-derive`
(`pack_encoding_is_stable`, `chunk_boundaries_are_stable`,
`patches_are_chosen_while_small_and_name_their_keyframe`). Changing any of
them, the cut, the field or variant order, the meaning of `changed` or the
key derivation requires `history-tree-v5` and `history-node-v5`. The API
addition (`GET /v1/last-change/{id}`) adds one endpoint and one response
type; `/v1/log` is unchanged.

`history-tree-v1` and `history-node-v1` (ADR 0013 as first written) stored each
node as one row of the bare postcard `HistoryNode` (32-byte ids and child
addresses), keyed by `Hash::of_object("history-node-v1", bytes)`.
`history-tree-v2` and `history-node-v2` (ADR 0027) stored postcard `Flat` and
`Split` rows, and `history-tree-v3` and `history-node-v3` (ADR 0037) added
`Patch` and `SplitPatch` rows (whose list patches stored each set chunk's
successor), each keyed by `Hash::of_object` of its kind and bytes, with a
`history-tree-v*` value of 32 bytes, the root's row hash. Current servers
neither read nor write any of them.

## Git ids (new derived kinds and API, ADR 0090)

The first step of the git wire protocol. Five derived kinds (table above)
and one endpoint; no change to `Changeset`, `TreeNode`, hashing or the SQL
schema.

- **Commit bytes** are `leep_gitobj::commit_for`, the mirror's rule (ADR
  0049): the plain encoding (author, committer, time zones, encoding and
  extra headers from the `git.*` extras an import wrote) when it hashes to
  the changeset's `git.commit`; otherwise, under the `trailer` style, the
  message gets `Leep-Changeset: <id>` in its final trailer paragraph. Under
  `+provenance`, `agent.*` extras become `Leep-Agent-*` trailers first. A
  changeset with no files has git's empty tree.
- **The style is part of every native commit id**, so it is written once,
  through the new `MetaStore::put_derived_if_absent` (stores a row only if
  none is there and returns the row that won; atomic on Postgres and
  SQLite). It is undone only by `repair drop --kind git-style-v1`, which
  drops every git id derived under it.
- **Not the bridge's maps.** `leep-to-git-v1` and `git-to-leep-v1` keep
  their meaning: what an import or a mirror recorded (and a GC root, ADR
  0059). For a commit the export reproduces, the two agree.
- `GET /v1/git/style` → `{"style": null | "<style>"}`; `POST /v1/git/style`
  with `{"style": "<style>"}` records it or answers the same one; another
  is 409, an unknown one 400.

## Rename detection (no persisted change)

ADR 0016. Renames are computed when displaying; no stored data, derived kind or
hash changed. The API additions are all optional, and absent fields mean the old
behavior:

- `GET /v1/diff` query: `renames=true|false` (default false) and
  `rename_threshold=0..100` (default 50; anything else is 400, also when
  `renames` is false). Paged diffs (`limit`) are under "Page cursors".
- `DiffResponse`: `renames: [RenameEntry]` and `renames_truncated: bool`, both
  `#[serde(default)]` and omitted from the JSON when empty or false. `entries` is
  unchanged: a rename is still a delete entry and an add entry.
  `RenameEntry { from, to, similarity: 0..100, exact }`, sorted by `to`; a path
  is in at most one rename; `exact` means same content hash and same kind.
- `GET /v1/log/{id}` query: `follow=true|false` (default false). It needs a file
  `path` (400 for none, or a directory).
- `ChangesetInfo`: `path_at` (the followed file's name in that changeset) and
  `renamed` (a `RenameEntry`, on the entry where the file got its name). Both are
  `#[serde(default)]`, omitted when absent, and set only by a follow log.

The similarity score is part of what clients see, not of what is stored: lines
keep their `\n`, compare by FNV-1a 64, and weigh by byte length;
`score = floor(200 * common_bytes / (bytes_a + bytes_b))`. Changing it is a
behavior change recorded in the ADR, not a format change.

## Ref names (no change to stored data)

Every ref write is checked by `leep_core::refname::validate`; reads and
deletes of names that already exist are never refused for their spelling. A
name is valid when it:

- is 1 to 255 bytes of printable ASCII, with no space and none of
  `~ ^ : ? * [ \`;
- has no `..`, no `@{`, no leading, trailing or doubled `/`;
- has no `/`-separated component that starts with `.` or `-` or ends with
  `.lock`;
- is not `@` (the working copy's base) or 64 hex digits (a changeset id), so
  resolving a revision is never ambiguous.

Namespaces: a branch is any valid name outside `tags/`. A tag named `v1` is the
ref `tags/v1`. Tags are write-once: the server accepts creating one
(`expected: null`) or deleting one (`new: null`) and refuses to move it to
another changeset or to `land` onto it, both with 400. A delete is asked for
with `new: null` in the body, as every client has sent it: a body without
`new` is 400. The server also refuses
to delete a ref that a land policy (signatures, review) protects. A revision
is looked up as a ref, then a full changeset id, then `tags/<rev>`, so a
branch or id always wins over a tag of the same short name.

## Merge conflicts report clean changes (additive API field, ADR 0019)

`POST /v1/merge` answered a conflict with only the list of conflicts, so a
client could not rebuild the merged tree. `MergeResponse::Conflicts` now also
carries `clean`: for every path that merged cleanly and differs from
`parents[0]`, the `FileChange` relative to `parents[0]`. It is the same field
`RebaseResponse::Conflicts` and `LandResponse::Conflicts` have. It is optional
on the wire (`#[serde(default)]`), so old clients ignore it and a client reading
an older server's answer sees an empty map. No changeset, tree, hash or derived
encoding changed.

The client adds two optional fields to `.leep/state.json`, which is not an
API: `merge_in_progress` (`other`, `message`, `added`) and `pick_in_progress`
(`from`, `message`, `revert`, `added`). Absent means none. The changesets they
lead to use existing fields: a merge has `parents = [base, other]`, a
cherry-pick keeps the original's author, message and `extra` plus
`leep.rebased_from`, and a revert carries `leep.revert_of` (an `extra` key,
the id of the reverted changeset) and the message `Revert "<first line>"`,
a blank line and `This reverts <id>.`.

Both later gain the optional `wrote`: an object from each path the operation
writes or removes to the content hash it writes there (`null`: removed),
recorded before its first write. `--abort` throws away only those paths, and
after a cut-off write only where the disk holds that content. Absent in a
state an older leep wrote; `--abort` then still throws away, and names, the
edits of the conflicted paths and of the files the operation added, and
keeps every other edit, which it cannot be sure of. `overlaying` gains the
optional `aborting` (`true` while an `--abort` puts its paths back; absent
means `false`), so that a cut-off abort is named as one, and the optional
`discarded` (the paths the abort throws away, recorded before its first
write; absent means none), so that the run that finishes a cut-off abort
names them too. A merge or pick whose write stopped and could not put back
every file stays recorded next to `overlaying`. `overlaying` also gains the
optional `unsure` (`true` when the abort's stop was recorded without
`wrote`, which the abort fills in before its first write; absent means
`false`), so that a rerun still says it cannot be sure. While an abort runs,
`.leep/abort-progress` lists each path it has put back, one JSON string per
line, appended once the path is written; a rerun reads it to name as
discarded only what was put back, and the finished abort removes it.
Both also gain the optional `wrote_kinds`: an object from each path in
`wrote` that the operation writes a file to, to the kind it writes there
(`regular`, `executable`, `symlink`), so that a mode change alone tells a
path it wrote from one edited since. A path missing from it (a state from
a leep before it) is told by its content alone. A file system that keeps
no modes matches any kind but a link.
Both also gain the optional `kept_aside` (ADR 0019, amendment of
2026-12-28): the paths of the uncommitted changes the merge, cherry-pick or
revert went on with, on paths it does not write, recorded with the rest
before its first write; absent means none. The commit that ends the
operation leaves those paths out of its tree and keeps them as uncommitted
changes; status names them. An older leep ignores the field: a commit it
makes to end such an operation takes those changes into the commit, as it
takes every change on disk. The operation names them on stderr when it
starts, so the user sees them either way.
Both also gain the optional `resolved`: the paths `leep resolve` marked
resolved while the operation is in progress, in the order marked; absent
means none. A resolve run again on one of them, when no conflicted path
matches, says it is already resolved (exit 6) instead of that no
conflicted file matches. An older leep ignores the field, and one that
rewrites `state.json` drops it; a resolve run again then gives the older
answer.

`leep undo` in a working copy keeps a new file, `.leep/undo.json`: a JSON
array with one object per ref whose undo was sent and whose outcome was not
printed yet (`name`, the ref; `undone`, the entry taken back; `newest`, the
ref's newest log entry when it was sent; `from` and `to`, the ids of the
swap, `null` for none; the optional `actor`, the caller's principal), at
most 32, written before the swap is sent and removed once undo has printed
what it did. The next undo of that ref reads it to tell a run again from
an undo of the undo (docs/CLI.md, "Taking back a ref's moves"). A file
that does not parse, or is over 64 KiB, is ignored. An older leep never
reads it; `leep init` over an old copy moves it aside with the other
records.

`overlaying` gains the optional `clean_op` (ADR 0019, amendment of
2026-12-28), written by a merge, cherry-pick or revert with nothing to stop
on (clean, or a fast-forward) before its first write: an object with `by`
(`merge`, `cherry-pick` or `revert`), `wrote` and the optional
`wrote_kinds`, as a stopped merge's. Such an operation keeps uncommitted
changes on paths it does not write, so a cut-off one is given up by its
own `--abort`, which puts back only the paths in `overlaying.paths` that
hold what `wrote` says, keeps every other change, and keeps a path edited
since as it is. A cut-off `--abort` of it keeps `clean_op`, with `wrote`
set to what it found on disk, so its rerun tells a path it put back from
one edited since. Absent: no such operation, the refusal as before. An
older leep ignores the field and refuses as it always did, naming `leep
checkout --force BASE`, which puts back every file and drops the changes
the operation kept too (with a copy of each, but not of a file over 64 MiB,
in `leep saved`); its `--abort` says no merge is in progress.

An older leep ignores the new fields. Its `--abort` on such a state does
what it always did: it puts the whole working copy back to the base and
drops every other uncommitted edit, the ones a newer leep would keep too.
An older leep that rewrites `.leep/state.json` (any command that saves it,
`leep restore` for one, which an older leep does not refuse during a
cut-off) drops the new fields. A later `--abort` by this leep then sees a
stop without `wrote`, as an older leep recorded it: it throws away the
edits of the conflicted paths and of the files the operation added, keeps
every other edit and says it cannot be sure (`sure: false`). A cut-off
abort that lost `aborting` and `discarded` is refused as a cut-off write
instead, and its rerun names only what it throws away itself, not what the
earlier run did.

### What is checked when `.leep` is read (no format change)

leep checks a working copy's records each time it opens them, before any
command reads or writes through them. Every repository path in
`state.json` must be a plain relative path inside the working copy, with
no `.` or `..` part, no reserved name (`.leep`, `.git` in any spelling),
and on Windows no `\`, `:` or device name. That covers the keys of `files`
and `sides`, `conflicts`, `unresolved`, the `added`, `wrote`,
`wrote_kinds`, `kept_aside` and `resolved` of a merge or pick, `overlaying` (with the
`wrote` and `wrote_kinds` of its `clean_op`), and a restack's
`stop_paths`, `stop_kinds`, `took_ignored` and `aborting.discarded`. The
same goes for `prefixes` in `config.json`, where `""` is the root, and for
the paths in `abort-progress`. The folders in `workspace.json` and
`workspaces.json` must be absolute. `.leep` itself, and the files and the
`tmp` and `saved` folders leep keeps in it, must not be links, except
`private.json`, which marks the checkout private whatever it is. A path
with a link among its folders counts as not there when leep reads it, as
the walk of the working copy already treated a link it met. A record that
fails is refused with one line that names the file and the field, and
nothing is changed.

leep never wrote a path that fails these checks, with one exception. The
reserved names now include every short name Windows can give `.leep` or
`.git` (`leep~2`, `git~3`, and so on), where before only `leep~1` and
`git~1` were reserved. A working copy that tracks a file or folder with
one of those names was accepted before, and is refused now. Rename the
file with an earlier leep, or from another checkout of the repository, and
clone again.

## SQL schema (leep-meta)

```
changesets(id BYTEA PRIMARY KEY, data BYTEA NOT NULL,          -- data = Changeset::encode(), or a zstd frame of it (ADR 0053)
           stored_at BIGINT)                                   -- migration 0007; SQLite: INTEGER; unix seconds of the first store
changeset_dicts(id BIGINT PRIMARY KEY,                         -- SQLite: INTEGER; migration 0003
                created_at BIGINT NOT NULL, data BYTEA NOT NULL) -- a zstd dictionary whose header id = id
store_features(name TEXT PRIMARY KEY,                          -- migration 0004
               added_at BIGINT NOT NULL)                       -- SQLite: INTEGER; unix seconds
refs(name TEXT PRIMARY KEY, target BYTEA NOT NULL)
derived(kind TEXT, key BYTEA, value BYTEA, PRIMARY KEY(kind, key))
ref_log(seq BIGSERIAL PRIMARY KEY,                             -- SQLite: INTEGER PRIMARY KEY AUTOINCREMENT
        name TEXT NOT NULL, old_target BYTEA, new_target BYTEA, -- 32-byte ids; NULL = no ref
        time BIGINT NOT NULL, actor TEXT, operation TEXT NOT NULL, message TEXT,
        land_id BYTEA, land_changeset BYTEA)                   -- migration 0005; NULL unless a keyed land
ref_log_name: INDEX ON ref_log(name, seq)
ref_log_land_id: UNIQUE INDEX ON ref_log(name, land_id) WHERE land_id IS NOT NULL
leases(scope TEXT NOT NULL,                                     -- migration 0006; 'land' for lands
       repo_id BIGINT NOT NULL DEFAULT 1,                       -- SQLite: INTEGER
       name TEXT NOT NULL, shard INTEGER NOT NULL DEFAULT 0,    -- land: the ref, shard 0
       holder TEXT NOT NULL, address TEXT NOT NULL,             -- holder: random per server process; its --advertise-url
       protocol INTEGER NOT NULL, meta TEXT NOT NULL DEFAULT '',-- per scope; land: protocol 1, meta ''
       epoch BIGINT NOT NULL,                                   -- +1 whenever the holder changes
       renewed_at BIGINT NOT NULL, expires_at BIGINT NOT NULL,  -- ms, the store's clock; 0 = released
       PRIMARY KEY (scope, repo_id, name, shard))
review_requests(id BIGSERIAL PRIMARY KEY,                      -- migration 0008; SQLite: INTEGER PRIMARY KEY AUTOINCREMENT
                repo_id BIGINT NOT NULL DEFAULT 1,              -- SQLite: INTEGER (and below)
                changeset BYTEA NOT NULL, target_ref TEXT NOT NULL,
                requester TEXT NOT NULL,                        -- a token name
                message TEXT NOT NULL DEFAULT '',
                created BIGINT NOT NULL,                        -- unix seconds, the server's clock
                state TEXT NOT NULL DEFAULT 'open',             -- 'open', 'landed' or 'withdrawn'
                closed BIGINT, landed_as BYTEA)                 -- set when it stops being open; on a withdrawn row:
                                                                -- superseding changeset, or own changeset = expired (ADR 0110)
review_requests_open: INDEX ON review_requests(state, target_ref, id)
review_requests_requester: INDEX ON review_requests(requester, id)
review_requests_changeset: INDEX ON review_requests(changeset)
review_request_reviewers(request_id BIGINT NOT NULL,           -- migration 0008
                         reviewer TEXT NOT NULL,                -- a token name; no rows = any reviewer
                         PRIMARY KEY (request_id, reviewer))
review_request_reviewers_reviewer: INDEX ON review_request_reviewers(reviewer, request_id)
sessions(id BIGSERIAL PRIMARY KEY,                             -- migration 0009; SQLite: INTEGER PRIMARY KEY AUTOINCREMENT
         repo_id BIGINT NOT NULL DEFAULT 1,                     -- SQLite: INTEGER (and below)
         principal TEXT NOT NULL,                               -- a token name, or 'anonymous'
         agent_session TEXT NOT NULL,                           -- the agent.session key
         agent_model TEXT, title TEXT NOT NULL DEFAULT '', approach TEXT NOT NULL DEFAULT '',
         task_key TEXT, target_ref TEXT, base BYTEA, head BYTEA,
         origin TEXT NOT NULL,                                  -- 'declared' or 'inferred'
         state TEXT NOT NULL DEFAULT 'active',                  -- 'active', 'landed', 'abandoned' or 'expired'
         created BIGINT NOT NULL, ended BIGINT, landed_as BYTEA) -- unix seconds, the server's clock
sessions_key: UNIQUE INDEX ON sessions(repo_id, principal, agent_session)
sessions_state: INDEX ON sessions(repo_id, state, id)
sessions_task: INDEX ON sessions(repo_id, task_key, id)
sessions_ended: INDEX ON sessions(ended)
session_paths(repo_id BIGINT NOT NULL DEFAULT 1,               -- migration 0009
              session_id BIGINT NOT NULL,
              kind TEXT NOT NULL,                               -- 'scope', 'claim' or 'touched'
              path TEXT COLLATE "C" NOT NULL,                   -- a repository path; SQLite compares bytewise anyway
              PRIMARY KEY (session_id, kind, path))
session_paths_path: INDEX ON session_paths(repo_id, path)
session_beats(session_id BIGINT PRIMARY KEY,                   -- migration 0009; UNLOGGED on Postgres
              at BIGINT NOT NULL)                               -- unix seconds the session was last heard from
session_beats_at: INDEX ON session_beats(at)
notes(id BIGSERIAL PRIMARY KEY,                                -- migration 0010; SQLite: INTEGER PRIMARY KEY AUTOINCREMENT
      repo_id BIGINT NOT NULL DEFAULT 1,                        -- SQLite: INTEGER (and below)
      kind TEXT NOT NULL,                                       -- 'finding', 'gotcha', 'decision' or 'howto'
      anchor_type TEXT NOT NULL,                                -- 'path' or 'changeset'
      anchor TEXT COLLATE "C" NOT NULL,                         -- a repository path, or a changeset id in hex
      at_changeset BYTEA, at_blob BYTEA,                        -- where a path anchor was resolved, and its file's content there
      line_start INT, line_end INT,                             -- lines of a file anchor, from 1; both or neither
      title TEXT NOT NULL, body TEXT NOT NULL DEFAULT '',       -- agent-written plain text
      principal TEXT NOT NULL,                                  -- a token name, or 'anonymous'
      agent_model TEXT, session_id BIGINT,                      -- informational: may name a session long gone
      trust TEXT NOT NULL DEFAULT 'agent',                      -- 'agent' or 'human', fixed at write
      endorsed_by TEXT, endorsed_at BIGINT,
      state TEXT NOT NULL DEFAULT 'open',                       -- 'open', 'superseded', 'retracted' or 'reported'
      superseded_by BIGINT,
      reported_by TEXT, reported_at BIGINT,                     -- who hid it by a report, and when
      created BIGINT NOT NULL,                                  -- unix seconds, the server's clock
      expires BIGINT)                                           -- when the sweep deletes it; NULL once endorsed
notes_anchor: INDEX ON notes(repo_id, anchor_type, anchor, id)
notes_principal: INDEX ON notes(repo_id, principal, created)
notes_open: INDEX ON notes(repo_id, principal) WHERE state = 'open'
notes_expires: INDEX ON notes(expires)
notes_reported: INDEX ON notes(reported_by, reported_at) WHERE reported_by IS NOT NULL
events(seq BIGSERIAL PRIMARY KEY,                              -- migration 0011; SQLite: INTEGER PRIMARY KEY AUTOINCREMENT; logged
       repo_id BIGINT NOT NULL DEFAULT 1,                       -- SQLite: INTEGER (and below)
       kind TEXT NOT NULL,                                      -- 'session.started', 'session.paths', 'session.ended', 'ref.landed', 'note.added', 'note.endorsed', 'note.superseded', 'conflict.predicted'
       session_id BIGINT,                                       -- the session it is about or came from
       principal TEXT NOT NULL,                                 -- a token name, or 'anonymous'
       subject TEXT NOT NULL,                                   -- 'session:N', 'note:N' or a changeset id in hex
       paths TEXT NOT NULL DEFAULT '[]',                        -- JSON array of at most 16 repository paths
       payload TEXT NOT NULL DEFAULT '{}',                      -- JSON object: the event's facts (EventFacts)
       created BIGINT NOT NULL)                                 -- unix seconds, the emitting server's clock
events_epoch(id INT PRIMARY KEY CHECK (id = 1),                -- migration 0011; one row
             epoch TEXT NOT NULL)                               -- random, 16 hex digits; new on a restore
```

`ref_log` (ADR 0018) is appended in the transaction of every ref create, move
or delete and never updated or deleted. `old_target` is NULL for a create,
`new_target` for a delete; `time` is unix seconds by the writing server;
`actor` is the token name or NULL; `operation` is a short label (`land`,
`cas`, `undo`, `import`, or a client's own, see "Ref log" below). Tables and
index come from migration 0001; databases made before the ref log existed
gain them on upgrade, and refs that moved before then simply have no rows.

Migration 0002 (`analyze_thresholds`, ADR 0042) changes no table, column or
index. On Postgres it sets storage parameters so autovacuum re-analyzes the
large tables sooner: `derived (autovacuum_analyze_scale_factor = 0.01,
autovacuum_analyze_threshold = 10000)` and `changesets
(autovacuum_analyze_scale_factor = 0.02, autovacuum_analyze_threshold =
10000)`. The SQLite migration of the same number does nothing; it keeps the
two backends' versions equal.

Migration 0003 (`changeset_dicts`, ADR 0053) adds the dictionaries table,
empty. Nothing else changes, and a server keeps writing plain changeset rows
until the table has a row; see "Changeset rows" below.

Migration 0004 (`store_features`, ADR 0055) adds the table of format
features, and inserts `changeset-zstd-dict` if `changeset_dicts` has a row;
see "Format features" below.

Migration 0005 (`land_ids`, ADR 0057) adds the nullable `ref_log` columns
`land_id` (16 to 32 bytes, the client's id) and `land_changeset` (32-byte id
of the changeset the land asked for; `new_target` is where it went) and the
unique partial index `ref_log_land_id`. A move made by a land that carried a
`land_id` writes both in its entry; every other entry leaves them NULL, and
writes exactly the columns of v4. An id is unique per ref. The rows are read
by `MetaStore::find_lands`, never changed, and kept with the entry. v4
servers neither read nor write the columns.

Migration 0006 (`leases`, ADR 0056) adds the lease table, empty. Servers
write it only with `--land-coordination on` (and, later, for the indexer
scope of ADR 0058); older servers never read it, so the migration tolerates
them. See "Leases" below.

Migration 0007 (`changeset_stored_at`, ADR 0059) adds the nullable
`changesets.stored_at`: unix seconds, by the clock of the server that first
stored the changeset. Every `put_changeset*` writes it on insert and a
repeated store keeps the first value; `compact-changesets` rewrites `data`
only. With no default it is a catalog-only change on both backends: no row
is rewritten. Rows stored before the migration, and rows a v6 server stores
after it (v6 never names the column), stay NULL and read through
`MetaStore::changesets_stored_at` as the migration's
`schema_migrations.applied_at`. Changeset garbage collection ages changesets
by it, never by the client's `Changeset::timestamp`. Backups (ADR 0026) copy
the column with that substitution already made, so a restore, whose own
migrations run later, keeps every row's age.

Migration 0008 (`review_requests`, ADR 0086) adds the two review request
tables and their indexes, empty. Older servers never read them, so the
migration tolerates them. See "Review requests" below.

Migration 0009 (`sessions`, ADR 0095) adds the three session tables and
their indexes, empty. Older servers never read them, so the migration
tolerates them. See "Sessions" below.

### Changeset rows (ADR 0053)

`changesets.data` is one of:

- **Plain**: the canonical postcard bytes, `Changeset::encode()`. Every row
  written before ADR 0053, and every row written while `changeset_dicts` is
  empty, a changeset whose frame would not be smaller, or one over 256 MiB.
- **Compressed**: one zstd frame (magic `28 b5 2f fd`) whose content is
  exactly the canonical bytes. The frame header records the content size
  (required; at most 256 MiB, which bounds the decoded size; readers never
  reserve more than 1 MiB on the header's word and decode larger frames as
  a stream with a window of at most 8 MiB) and the dictionary id: a `changeset_dicts.id`,
  or 0 (absent) for a frame made without a dictionary. No checksum: the id
  check covers it. Written at level 9; the level is not part of the format.

A reader that finds the magic decompresses with the named dictionary,
decodes and compares the id with the row key; if that fails it decodes the
row as plain bytes, since a plain changeset with 40 parents whose first id
starts `b5 2f fd` begins with the magic too. A row that is neither is
`Error::Storage` ("corrupt changeset row", or "needs dictionary N, which
changeset_dicts lacks"). Writers never store plain bytes that start with the
magic; they compress them, with dictionary 0 if there is none.

`changeset_dicts.data` is a zstd dictionary (magic `37 a4 30 ec`, then the
dictionary id as `u32` little-endian), trained with zstd's
`ZDICT_trainFromBuffer` on canonical changeset bytes; its header id must
equal the row's `id` (ids start at 1). Rows are added by `leep-server
compact-changesets` and by a server's automatic compaction (ADR 0101), and
never changed or deleted. The automatic compaction trains 16 KiB, 60 KiB
and 64 KiB dictionaries at 100, 1,000 and 10,000 changesets and tells them
apart by size alone (at most 16 KiB, at most 60 KiB, larger); the size is
not otherwise part of the format, and `created_at` tells it when a
dictionary is old enough for every server to know it. Rows in different stores
of the same history are different bytes; only the decoded changesets and
their ids compare.

### Format features (ADR 0055)

A `store_features` row names something the store's rows use that a reader
must understand. Every binary that has the table reads it when it opens the
store and refuses to start if a name is unknown to it. A tool records a
feature before it writes the first row that needs it. Nothing removes one,
but for `review-by-changeset`: what that adds is derived from rows older
versions still write in full, so `index-reviews --undo` can take it back.
Names so far:

| Name | Meaning | Recorded by |
|---|---|---|
| `changeset-zstd-dict` | `changesets.data` may be a zstd frame made with a `changeset_dicts` dictionary (ADR 0053) | `compact-changesets`, before it stores or uses a dictionary; a server's automatic compaction (ADR 0101), before the first dictionary it stores and before it rewrites rows; migration 0004 for a store that already has one |
| `gc-mark-segments` | GC marks live only in segments; the `gc-mark-v1` rows are being or have been deleted, so a `gc` that would trust them must not run (ADR 0103) | `gc --retire-mark-rows`, after it imports the rows into a segment and before it deletes any |
| `derived-segments` | `skiplist` and `history-tree-v4` rows are being or have been deleted where a live derived segment holds their values, so a binary that reads only rows (and would derive whole histories again, and whose `gc` would delete live segments) must not run (ADR 0104) | a server in `--derived-segments retire`, before the first row it deletes |
| `derived-segments-2` | rows of family `changeset-v2` (`generation`, `last_merge-v1`, `root_tree`, `log-filter-v1`) are being or have been deleted where a live derived segment holds their values, so an ADR 0104 binary (which reads only `changeset-v1` and whose `gc` would collect `changeset-v2` segments as orphans) must not run (ADR 0105) | a server in `--derived-segments retire`, before the first `changeset-v2` row it deletes |
| `derived-segments-3` | rows of family `content-v1` (the code search rows `blob-trigrams-v2`, `tree-trigrams-v2` and their keyframes) are being or have been deleted where a live derived segment holds their values, so a binary of ADR 0105 or before (which reads no `content-v1` segment, and whose `gc` refuses the family's manifest row) must not run (ADR 0106) | a server in `--derived-segments retire`, before the first `content-v1` row it deletes |
| `review-by-changeset` | decisions trust the `review-by-changeset-v1` rows to name every reviewer, so a binary that stores a review without one must not run (ADR 0128) | `index-reviews`, before it sets the write guard (below) |

Binaries from before migration 0004 do not read the table.

### Write guards (ADR 0128)

A store can refuse rows of a derived kind from a server that does not know the
kind's rules, also from one that is already running. The kinds that can have a
guard are `leep_core::store::GUARDED_KINDS`; today that is `review-v1`, under
the name `review_index`. `index-reviews` sets it and its `--undo` removes it. No
migration ever does.

| Backend | Objects | Who passes |
|---|---|---|
| Postgres (14 or newer, for `CREATE OR REPLACE TRIGGER`) | trigger `leep_guard_review_index` on `derived`, for inserts and updates, and the function of the same name | a statement that sets `leep.review_index` to `on` for itself, which only `MetaStore::put_derived_declared` makes |
| SQLite | triggers `leep_guard_review_index` (inserts) and `leep_guard_review_index_update` (updates) on `derived`, which name the collation `leep_review_index` | any process that registers the collation, which every binary with this section does; an older one cannot insert into or update `derived` at all, whatever the kind |

Reads and deletes pass on both. The triggers are made and removed at run time,
not by a migration, so they are not part of the schema version (ADR 0023): a
migration would raise the version and shut out the older servers the guard is
meant to work beside until they stop. A snapshot and a restored store have the
guard if the feature `review-by-changeset` is among their rows, and not
otherwise.

### Schema versioning (ADR 0023)

```
schema_migrations(version BIGINT PRIMARY KEY,   -- SQLite: INTEGER
                  name TEXT NOT NULL,
                  applied_at BIGINT NOT NULL,   -- unix seconds
                  checksum TEXT NOT NULL)       -- hex BLAKE3 of the migration SQL, CRLF as LF
```

Migrations live in `crates/leep-meta/migrations/{sqlite,postgres}/NNNN_name.sql`
and are compiled into the binary. Rules:

- Versions are 1, 2, 3... with no gaps, the same in both backends. A database
  at version N has every migration up to N and no other.
- **An applied migration is immutable.** Never edit, reorder, renumber or
  delete a migration that has been merged: its checksum is recorded in every
  database that ran it, and a mismatch stops the server. Fix mistakes with a
  new migration.
- Every schema change is a new numbered migration in both backends, plus a
  fixture of the schema it upgrades from in `migrate_tests.rs`.
- Only 0001 is idempotent (`IF NOT EXISTS`); it must be, to finish databases
  that predate the ref log. Later migrations run exactly once. The one
  exception is 0005, whose Postgres columns and index (and SQLite index) are
  `IF NOT EXISTS` so the index can be built by hand `CONCURRENTLY` first
  (ADR 0057).
- A migration runs in a transaction together with all the others pending in
  that run, so it must not contain statements that cannot (`CREATE INDEX
  CONCURRENTLY`, `VACUUM`).
- A server refuses a database whose newest version is above its own. The
  newest version is exported as `leep_schema_version`.

## Ref log (new table and API fields, no change to stored objects)

ADR 0018 adds the `ref_log` table above, `MetaStore::cas_ref_logged` and
`ref_log`, `GET /v1/reflog` and `GET /v1/reflog/{name}`, and the optional
`operation` and `message` fields of `POST /v1/refs/{name}`. No changeset, tree,
hash or derived encoding changed. Rules:

- `seq` increases with every entry in the store; entries of one ref replay, oldest
  first, to its current value (each `old` is the previous `new`).
- A swap that loses, and a swap with `expected == new`, write no entry.
- `operation` from a client is 1 to 32 bytes of `a-z 0-9 - _ .`, defaults to
  `cas`, and may not be `land` or `import`; `message` is up to 256 bytes with
  no control characters. `actor` is never taken from a request.
- Entries are never removed. Both targets of every entry are roots of the
  changeset sweep (ADR 0059), so a changeset an entry names is never
  deleted.

## Leases (new table, `MetaStore` methods and headers, ADR 0056)

The `leases` table above holds which server holds one kind of work (`scope`)
over one name and shard. Land coordination uses scope `land`: per ref
(`name`, shard 0), which server batches its lands.
A row is written only by single conditional statements: take or keep
(`INSERT ... ON CONFLICT DO UPDATE ... WHERE` the row is the claimant's own,
or `expires_at` has passed, or `renewed_at` is older than the caller's
`stale_after`, which the coordinator sets to the TTL, so a lease is taken over
exactly one TTL after its last renewal), renew (`UPDATE ... WHERE holder AND epoch`) and release (the same,
setting both times to 0 so `epoch` keeps growing). Times are milliseconds by
the database's clock on Postgres and by the process clock on SQLite.
`repo_id` is 1 until repositories exist (ADR 0054). Rows are hints about
where lands are batched and are never needed to read anything: a backup does
not copy them and a restore clears the table. `MetaStore` gains
`supports_leases`, `lease`, `acquire_lease`, `renew_leases` and
`release_lease`, keyed by `LeaseKey` (scope, repo_id, name, shard), with the
timing passed per call; the defaults refuse, which leaves a backend without
them uncoordinated. `check_lease_contract` checks them.

On the wire nothing a client sends or reads changed. Between servers:

- A forwarded `POST /v1/land` carries the client's body byte for byte and its
  `Authorization` header, plus `Leep-Land-Forward: v=1; epoch=<n>;
  from=<holder>`. The header is an unauthenticated hint, honoured only from
  an address in the receiving server's `--peer-url-prefix` hosts or
  `--peer-cidr` networks; from anywhere else the request is an ordinary land.
- A server that does not coordinate the ref answers such a land `503` with
  `Leep-Land-Not-Leader: 1` and an `ErrorResponse` body; the sender routes the
  land again. Clients never see it.
- With coordination on, `GET /v1/health` carries `Leep-Instance: <holder>`,
  which a server uses to check that its `--advertise-url` reaches itself.

## Review requests and creators (new tables, derived kind and API, ADR 0086)

No changeset, tree or hash changed. Added:

- The `review_requests` and `review_request_reviewers` tables above. A
  request is inserted with its reviewer rows in one transaction; ids only
  grow. The only update is the close, `UPDATE ... SET state, closed,
  landed_as WHERE id = $1 AND state = 'open'`, so a request is closed once
  and never reopened. Rows are never deleted. `state` text is fixed:
  `open`, `landed`, `withdrawn`. Backups copy both tables with their ids;
  a Postgres restore sets the id sequence to the highest restored id.
- `MetaStore::supports_review_requests`, `put_review_request`,
  `get_review_request`, `list_review_requests` and `close_review_request`
  (defaults refuse), checked by `check_review_request_contract`; and
  `put_changeset_with_derived_if_new(cs, rows, if_new) -> bool`, which
  writes `if_new` only in the store write that inserts the changeset
  (the default refuses `if_new` rows), checked by
  `check_insert_once_contract`, which `check_meta_store_contract` includes;
  and `put_changesets_with_derived_if_new(changesets, rows, if_new) ->
  inserted ids`, the same rule for a batch, each `if_new` row paired with
  the changeset whose insert it waits on (ADR 0129; a land batch's rebased
  copies of a squash), checked by the same contract. A
  request needs its target ref to exist (or a land policy to cover it), and a
  requester may have at most 100 open (`too_many_review_requests`).
- The derived kind `created-by-v1` (table above), an attestation for verify
  and repair (checked to decode; `repair drop` refuses it) that the
  changeset sweep deletes with its changeset.
- `ChangesetInfo::created_by` (`{principal, timestamp}`, omitted when
  absent), set only by `GET /v1/changesets/{id}`.
- `POST /v1/review-requests` (`CreateReviewRequest {changeset, target_ref =
  "main", reviewers = [], message = ""}` → `CreateReviewRequestResponse
  {request, existing}`), `GET /v1/review-requests` (filters `reviewer`,
  `requester`, `changeset`, `ref`, `state` or `open`, `before`, `limit` →
  `ReviewRequestsResponse {requests, next?}`), `GET
  /v1/review-requests/{id}` and `POST /v1/review-requests/{id}/withdraw`
  (→ `ReviewRequestEntry`). An entry is the request's own fields (`id`,
  `changeset`, `target_ref`, `requester`, `reviewers`, `message`, `created`,
  `state`, `closed?`, `landed_as?`) plus optional `created_by` and `title`,
  all in one object. Every field a client may omit has a default, and every
  optional answer field is omitted when absent.

Later additions (ADR 0087), all optional with `#[serde(default)]` and
omitted when empty, so older clients ignore them and older servers never
send them:

- `ReviewRequestEntry` gains `approved_by` and `rejected_by`: token names
  whose own current verdict on the requested changeset is an approval or a
  reject.
- `ReviewEntry` (`GET .../reviews`) gains `carried_from`: the changeset whose
  review this is, listed because it carries to the asked one (ADR 0085).
  `ReviewsResponse::via` is now set only when no review is the changeset's
  own and none carries.
- `AddReviewResponse` gains `on_refs` (refs a land policy covers whose
  first-parent chain already holds the changeset) and `taken_back`
  (changesets a reject or withdrawal was also written on).
- `ReviewStatusResponse` gains `on_refs` (the asked ref and the policy refs
  whose first-parent chain holds the changeset).

Nothing persisted changed.

Later additions (ADR 0089), likewise optional, `#[serde(default)]` and
omitted when empty:

- `PathReview` gains `carried_rule`, set with `carried_from`: `identical`
  (same old and new contents), `rebased` (the server's rebase of the
  original's change onto the judged changeset's base) or `union` (both
  sides' insertions at one place, kept whole). A client that does not know
  a value shows `carried_from` alone.
- `ReviewStatusResponse` gains `origins`: `[OriginStatus {from, reviews:
  [{reviewer, verdict}], carried, differs?, reason?}]`, the candidates named
  by `leep.rebased_from` (and the server's rows) that were compared, nearest
  first, each with the verdicts that would carry, whether they do, the
  reviewed path not reproduced (`differs`: the first one the check found,
  only; others may differ too) or another reason in words (`reason`).
  Candidates without such verdicts are not listed.
- `ReviewRequestEntry` gains `paths` (the first 16 paths the changeset
  changes, in path order) and `changed` (how many it changes).

Nothing persisted changed.

Later (ADR 0121), optional, `#[serde(default)]` and omitted when absent:
`ReviewRequestEntry` gains `outcome` (`pending`, `approved` or `rejected`,
derived on every listing from `reviewers`, `approved_by` and `rejected_by`;
a client decodes a value it does not know as `unknown`) and `verdicts`
(`[{reviewer, verdict, comment?, timestamp}]`, the non-withdrawn verdicts
behind `approved_by` and `rejected_by`, sorted by reviewer). A verdict does
not change `state`: a request stays `open` until it lands or is withdrawn.
Nothing persisted changed.

Later still (ADR 0092), optional and `#[serde(default)]`: `PathReview`
gains `carry`, the path's effective carry rule on the asked ref,
`identical` (a strict ref, a policy glob or an `OWNERS` `carry identical`
line) or `merged`; older servers leave it out. `ReviewStatusResponse`
gains `refused`, why a land is refused whatever the reviews (an `OWNERS`
line starting with `carry` that is no directive), with `approved` false. An identical-only refusal
fills the existing `OriginStatus.differs` and `reason`
(`P is identical-only (src/OWNERS)`). Nothing persisted changed.

Later again, optional, `#[serde(default)]` and omitted when empty:
`PathReview` gains `owners_files`, the `OWNERS` files in the target ref's
head whose names make up `owners` (deepest first, up to the first
`noparent`), and `carry_source`, set when `carry` is `identical`: what
made the path identical-only (`strict land ref`, `policy glob GLOB` or the
`OWNERS` file with the `carry identical` line). The CLI shows both; a
client that does not know them shows `owners` and `carry` alone. Nothing
persisted changed.

Later (ADR 0110), no column or state text changed:

- A request closed as **superseded** (its requester asked again about a
  descendant of its changeset, on the same ref, made after it) or
  **expired** (open past the server's `--review-request-expiry`, default
  3 days) is stored as `state = 'withdrawn'` with `landed_as` set, which a
  requester's withdrawal never sets: the superseding changeset, or the
  request's own changeset for an expiry. Older servers and clients read
  both as withdrawals.
- `ReviewRequestEntry` gains `closed_reason` (`landed`, `withdrawn`,
  `superseded`, `expired`; a client decodes values it does not know as
  `unknown`) and `superseded_by` (a changeset id), both optional,
  `#[serde(default)]` and omitted when absent; `landed_as` is omitted for
  withdrawn rows.
- `GET /v1/review-requests` takes `unanswered=true` (needs `reviewer`:
  leaves out requests that reviewer approved or rejected, and requests open
  to anyone that someone answered) and `wait=SECS` (holds a listing that
  lists nothing until it lists something or the wait, capped by the events
  long-poll bound, is over; a waiting listing takes an events waiter place
  and may be refused like a waiting event read). Older servers ignore both
  and answer at once.

## Check results and known-good refs (new derived kind and API, ADR 0091)

- The derived kind `check-v1` (table above): one row per (changeset, check
  name), keyed as `review-v1` is, never carried across rebases. It is an
  attestation for verify and repair (checked to decode and to be within
  bounds: name 1 to 64 of `a-z 0-9 - _ .`, `url` at most 2048 bytes without
  control characters, `summary` at most 4096 bytes; `repair drop` may drop
  it, since CI can post it again) and a GC root (ADR 0059 root 4), so it is not in
  `PER_CHANGESET_KINDS`.
- Refs named `green/<ref>` for every ref of the checks policy, moved only by
  the server. Their ref log entries have operation `promote` (now reserved,
  like `land` and `import`), actor the token whose result completed the
  required checks (none for a catch-up after a policy change), and message
  the check.
- Tokens file entries gain optional `"checks": [names]` (write role only).
  The checks policy file is `{"refs": {"<ref>": {"required": [names]}}}`,
  strict (`deny_unknown_fields`), and is part of the config fingerprint
  (section `checks_policy`); a tokens file with `checks` adds a
  `token-checks` section. Configs without either keep their fingerprint.
- `POST /v1/changesets/{id}/checks` (`PostCheckRequest {check, outcome:
  "pass"|"fail", url = "", summary = ""}` → `PostCheckResponse {check,
  outcome, promoted = [Promotion {ref, green_ref, from?, to}]}`), `GET
  /v1/changesets/{id}/checks` (→ `ChecksResponse {checks: [CheckEntry
  {check, outcome, by, url, summary, timestamp}], green_on = []}`), `GET
  /v1/refs/{name}/checks` (→ `RefChecksResponse {name, head, green_ref,
  green?, required = [], behind?, red? {first_failed, check, since_seq?}}`)
  and `GET /v1/refs/{name}/culprits?bad=&good=` (→ `CulpritsResponse {name,
  good?, bad, suspects: [Suspect {changeset, seq, operation, actor?, time,
  land_id?, land_changeset?, created_by?, author, title, agent_model?, paths
  = [], more_paths = false}], truncated, next?}`; query `limit` (100, at
  most 500) and `before` (a page's `next`)). `POST /v1/merge` now records
  an authenticated caller as the merge's creator (`created-by-v1`, if new). The two ref paths share the
  `/v1/refs/{*name}` route: the suffix meaning wins whenever the ref
  before it exists, and a ref whose own name ends in `/checks` or
  `/culprits` is answered as itself only when it does not.
- Error code `promotion_only` (422): a land, create or move of any
  `green/` ref, or a delete of one the checks policy names.

Later (ADR 0091 amendment), optional and left out when empty: the checks
policy file takes `"patterns": {"<prefix>*": {"required": [names]}}`
(report-only: no `green/` ref, no protection), with a fingerprint section
`checks_patterns` only when set. `RefChecksResponse` gains `pattern?` and
`missing = []`; `GET /v1/changesets/{id}/checks` takes `?ref=` and
`ChecksResponse` gains `required_for?`, `pattern?`, `required = []` and
`missing = []`. Nothing persisted changed.

## Sessions (new tables, store trait, API and header, ADR 0095)

No changeset, tree or hash changed. Sessions are coordination state:
advisory and expiring, never read by a land (the land-equivalence rule).
Added:

- The `sessions`, `session_paths` and `session_beats` tables above. A
  session is keyed by `(repo_id, principal, agent_session)`; ids only grow.
  An upsert is one transaction holding the row (`FOR UPDATE` on Postgres,
  `BEGIN IMMEDIATE` on SQLite) that rewrites the row, the path kinds whose
  lists changed and the beat (`at` only ever grows). An end is one
  `UPDATE ... WHERE state = 'active'` with optional conditions on the
  principal and the head. `state` text is fixed: `active`, `landed`,
  `abandoned`, `expired` (`idle` is never stored: it is an active session
  not heard from for 10 minutes); `origin`: `declared`, `inferred`; path
  `kind`: `scope`, `claim`, `touched`. A session's `last_seen` is its beat,
  or `created` when it has none (a Postgres crash empties the `UNLOGGED`
  table). The sweep sets `state = 'expired'` 24 hours after the last beat,
  deletes the paths 24 hours after `ended` and the session (with its paths
  and beat) 30 days after. Limits: keys (`agent_session`, `task_key`) 1
  to 128 bytes of printable ASCII without spaces; `principal` 1 to 128
  bytes without control characters; `title` one
  line of at most 200 bytes; `approach` at most 2048 bytes without control
  characters other than newline and tab; at most 64 scope paths and 64
  claims, each a repository path of at most 256 bytes; at most 256 touched
  paths, the deepest folded into their directories, and none with a
  control character; at most 1000 active
  sessions per principal. Backups (ADR 0026) leave the tables out, and a
  restore clears them, as for `leases`.
- `leep_core::coord::CoordStore` (`upsert_session`, `get_session`,
  `list_sessions`, `end_session`, `beat_sessions`, `sweep_sessions`,
  `count_sessions`), checked by `leep_core::memory::check_coord_contract`,
  and `MetaStore::coord_store()` (default `None`), which the SQL stores and
  `MemoryMetaStore` implement.
- Request header `Leep-Session: KEY` on any request: a heartbeat of the
  caller's active session of that key. Never refused; an unknown key or a
  value that is no key is ignored.
- `POST /v1/sessions` (`DeclareSessionRequest {session, title?, approach?,
  task_key?, target_ref?, base?, agent_model?, scope?, claims?}` →
  `DeclareSessionResponse {session, created}`), `GET /v1/sessions` (filters
  `path`, `task`, `principal`, `session`, `mine`, `state`, `all`, `before`,
  `limit` → `SessionsResponse {sessions, next?}`), `GET /v1/sessions/{id}`
  and `DELETE /v1/sessions/{id}` (→ `SessionEntry`). An entry is `{id,
  principal, session, agent_model?, untrusted: {title, approach}, task_key?,
  target_ref?, base?, head?, origin, state, stale?, created, last_seen,
  expires?, ended?, landed_as?, scope, claims, touched}`: text another agent wrote is
  under `untrusted`, and `state` and `origin` are strings a client shows as
  they are when it does not know them. Every field a client may omit has a
  default, and every optional answer field is omitted when absent. A server
  without sessions (`--sessions off`, or older) answers the routes 404.
- Error code `too_many_sessions` (400).
- `SessionEntry::stale` (ADR 0112, omitted when false): an `idle` session
  quiet past the server's `--session-stale-after` (default 2h). It raises no
  path notices (claims included) and `leep who` lists it apart; it lives
  until it expires as before. Older servers never send it.

## Overlap notices (additive API, store trait method, ADR 0096)

No table, column, index or stored encoding changed; nothing is
persisted. Added:

- `CoordStore::near_paths(NearQuery {paths, siblings, exclude, per_range,
  limit}) -> Vec<NearRow {session, kind, path}>` (checked by the coord
  contract): path rows of active sessions equal to a path or a directory
  above it, below it, and with `siblings` below its directory; each exact
  path (claims first) and each range capped at `per_range`, the whole at
  `limit`, ordered claims first, then rows on an exact probe, then by path
  and session (`NearQuery::order`); the sessions come without their path
  lists. `SessionFilter.skip_paths` (default `false`) leaves a listing's
  path lists empty, and `SessionFilter.origin` (default `None`) keeps only
  sessions of that origin.
- `Notice {level, session?, principal?, changeset?, count?, by?,
  similarity?, untrusted: {title?, path?, other_path?, task_key?}}`.
  `level` is `near`, `in_scope`, `same_file`, `claimed`,
  `possible_duplicate` or `landed`, lowest first, and a client shows one it does not know as it
  is; `by` is `task_key` or `similar`; `similarity` is a percentage.
  Agent-written text is only under `untrusted`. Absent fields are omitted.
- Optional `notices: [Notice]` (omitted when empty, default empty) on
  `CreateChangesetResponse`, `DeclareSessionResponse` and
  `SessionsResponse`, and beside the fields of the `POST /v1/land` answer:
  `LandAnswer` is `LandResponse` flattened with `notices`, so `status` and
  every other field are where they were and a client reading
  `LandResponse` ignores the field.
- `GET /v1/notices` → `NoticesResponse {notices}` (the caller's session
  named by `Leep-Session`; empty without it; 404 without sessions) and
  `GET /v1/sessions/{id}/overlaps` → `OverlapsResponse {session,
  overlaps}` (404 for an unknown session).
- Request header `Leep-Notices: near | in_scope | same_file | claimed |
  possible_duplicate | landed | off`: the lowest level an answer carries
  (default `same_file`); an unknown value counts as absent. Forwarded lands
  carry it and `Leep-Session` to the coordinating server.

## Context packs (additive API, ADR 0097)

No table, column, index or stored encoding changed; nothing is persisted.
Added:

- `POST /v1/context`: `ContextRequest {task, paths?, ref?, session?,
  task_key?, budget_bytes?}` (every field but `task` optional, `task`
  default empty; `ref` default `main`; `session` default the
  `Leep-Session` header) → `ContextPack {ref, head, session?,
  budget_bytes, bytes, files, owners, history, in_flight, ref_health?,
  duplicates, cut?, omitted?}`. A read token may call it. 400 for a task
  over 4096 bytes, more than 64 paths, a path with a control character, a
  bad ref name, or no task and no session with a title; 404 for a ref that
  does not exist. `budget_bytes` is clamped to 1024..=262144 (default
  32768).
- Items, each with `id` (stable; safe to print) and `bytes` (the exact
  size of the item's JSON), and agent-written text only under `untrusted`
  (`ContextText {path?, title?, author?, agent_model?, agent_session?,
  owners?, owners_files?, carry_file?, paths?}`, each absent when empty):
  `ContextFile {id, bytes, why, matches?, co_changes?, untrusted}` (`why`
  holds `seed`, `search`, `co_change`); `ContextOwners {id, bytes, carry?,
  untrusted}` (`carry` is `identical` or `merged`); `ContextChange {id,
  bytes, changeset, time, created_by?, concurrent?, untrusted}`;
  `ContextWork {id, bytes, ...Notice}` (a `Notice` of ADR 0096 flattened
  beside `id` and `bytes`); `ContextRefHealth {id, bytes, head, green_ref,
  green?, behind?, red?, required_checks?, suspects?}` with
  `ContextSuspect {changeset, seq, actor?, time, created_by?, untrusted}`.
- `cut: [{section, items, bytes}]` (what the budget left out) and
  `omitted: [{section, reason}]` (in `cut`, `section` may also be
  `suspects`: suspects dropped so that the ref health item fits; in
  `omitted`, `section` is `search`, `co_change`,
  `owners`, `history`, `in_flight`, `ref_health` or `duplicates`;
  `reason` is `timeout`, `error` or `off`), both omitted when empty. A
  client shows a section, `why` or reason it does not know as it is.
- Same request on the same state, same bytes.

## Notice and pack refinements (additive API, ADR 0095, 0096 and 0097 amendments)

No table, column, index or stored encoding changed; nothing is persisted.
Added:

- `Notice.via?` (omitted when absent, default absent): `related` on a
  context pack's `in_flight` item met only on a file related to the task,
  never on one of the agent's own paths; `untrusted.path` then names that
  file. A client shows a `via` it does not know as it is (the CLI quoted
  and escaped, the MCP tools as `?` unless it is a plain word).
- `possible_duplicate` by `task_key` may now come on any answer carrying
  notices (creates, lands, `GET /v1/notices`, listings), not only on
  declarations. No shape changed.
- Request header `Leep-Target-Ref: <ref>` on `POST /v1/changesets`: the
  ref the work is meant to land on. A session inferred from the changeset
  records it as its `target_ref` when it has none; a bad name is ignored.
  The CLI sends its working copy's target ref, `leep-mcp` the
  `target_ref` of `leep_commit_and_land`. Nothing else changes; older
  servers ignore it.
- `Notice.by` may be `task_key` on a `landed` notice too: the changeset
  was landed by a session with the caller's task key, which `session`,
  `principal` and `untrusted.task_key` then name. No shape changed.
- `Notice.landed_on?` (omitted when absent): on a `landed` notice for a
  session that named no target ref, the ref the server took it to land on
  (its `--default-ref`). A client says "landed on <ref>" then, not "your
  target ref".
- `ContextOwners` and `ContextChange` items may cover several files: one
  item per distinct owners answer, or per changeset that last changed the
  files, with `untrusted.path` its first file (and the id of that file)
  and `untrusted.paths` every file it covers, that one first, when more
  than one. An older client reading only `path` sees the first file.

## Notes (new table, store trait, API, tokens file field, ADR 0098)

No changeset, tree or hash changed. Notes are coordination state, never
read by a land. Added:

- The `notes` table above (migration 0010). A note's text (`title`,
  `body`, `anchor`) is never rewritten; `state`, `superseded_by`,
  `endorsed_by`, `endorsed_at` and `expires` change only by conditional
  `UPDATE ... WHERE state = 'open'`. Stored words are fixed: `kind`
  `finding`, `gotcha`, `decision`, `howto`; `anchor_type` `path`,
  `changeset`; `trust` `agent`, `human`; `state` `open`, `superseded`,
  `retracted`, `reported`. `expires` is the end of an open note's life
  (90 days after `created` for `agent`, 365 for `human`, `NULL` once
  endorsed) and 30 days after a note closed; the sweep deletes rows past
  it. `at_changeset` is set for every note the server wrote (the
  changeset anchor itself, or the revision a path anchor was resolved
  at); `at_blob` only for a file anchor. Limits: `title` one line of 1 to
  200 bytes, `body` at most 4096 bytes, `agent_model` at most 128 bytes,
  none with a C0 or C1 control
  (a body may hold `\n`), U+061C, U+180E, U+200B to U+200F, U+2028 to
  U+202E, U+2060 to U+206F, U+FEFF, U+FFF9 to U+FFFB or U+E0000 to
  U+E007F; `anchor` a repository path of at most 256 bytes under the
  same rule, or a full changeset id; `lines` need a file anchor, `1 <=
  start <= end <= 10,000,000`; at most 200 open notes, 30 written in the
  last hour and 100 in the last day per principal. Backups (ADR 0026) copy every row with its
  id; a restore into Postgres moves the id sequence past them.
- `CoordStore::add_note`, `get_note`, `list_notes(NoteFilter {path,
  changeset, principal, states, before, limit})`, `notes_at(anchors,
  cap)`, `change_note(id, NoteChange {Retract{by} | Report{by, max_per_hour} |
  Revoke | Endorse{by}}, at)`, `revoke_notes(principal, at)`,
  `unreport_notes(id?, reporter?)` and
  `sweep_notes(now, limit) -> NoteSweep {expired, closed}`, checked by
  `check_notes_contract` (part of `check_coord_contract`). A store whose
  schema predates 0010 answers `NotFound`.
- `POST /v1/notes` (`AddNoteRequest {kind, anchor: {type, value}, at?,
  lines?: [start, end], title, body?, supersedes?, agent_model?}` →
  `NoteEntry`), `GET /v1/notes` (filters `path`, `changeset`, `principal`,
  `mine`, `state`, `all`, `before`, `limit` → `NotesResponse {notes,
  next?}`), `GET /v1/notes/{id}` and `DELETE /v1/notes/{id}` (→
  `NoteEntry`), `POST /v1/notes/{id}/report` (→ `ReportNoteResponse
  {note, hidden}`). An entry is `{id, kind, trust, endorsed_by?, state,
  principal, anchor_type, at?, lines?, session?, created, expires?,
  superseded_by?, reported_by?, bytes, untrusted: {title, body?, anchor,
  agent_model?}}`:
  text an agent wrote is only under `untrusted`; `kind`, `trust` and
  `state` are strings a client shows as they are when it does not know
  them (`state` may be `expired`: open, past `expires`, not yet swept).
  Every field a client may omit has a default, and every optional answer
  field is omitted when absent. A server without notes answers the routes
  404.
- Error code `too_many_notes` (400). Past the hourly limit the answer is
  429 `rate_limited` with `Retry-After`, as it is for a report from a
  principal that hid 30 notes in the last hour. Superseding another principal's
  note is 403, one no longer open 409.
- Tokens file: an optional `"kind": "agent" | "human"` per token (absent
  is `agent`). The file refuses unknown fields, so a server older than
  this change refuses a file that uses it. `WhoAmIResponse.kind?`
  (omitted when authentication is off).

## Notes: staleness, endorsement and the pack section (additive, ADR 0098 second change)

No table, column, migration or stored encoding changed: `endorsed_by`
and `endorsed_at` existed since 0010 and are now written. Added:

- `NoteEntry` gains `endorsed_at?` (Unix seconds), `endorsed` (true only
  while the endorsement holds: the note is open, endorsed and checked not
  stale; omitted when false) and `stale?` (`true` when the anchor's file
  at the ref's head is not the content the note was written against, or
  the path is gone; `false` when checked fresh; omitted when unknown: not
  checked, a tree that could not be read, or a missing `at_changeset`).
  `endorsed_by` stays set for audit when an endorsement lapses.
  Changeset notes are never stale.
- `GET /v1/notes` takes `ref=` (default the server's default ref; 404 if
  a named ref does not exist): the head staleness is judged at. `GET
  /v1/notes/{id}` judges it at the default ref.
- `POST /v1/notes/{id}/endorse` with `{}` → `NoteEntry`. 403 (`forbidden`)
  unless the token is `kind: human`, may review, is named by `OWNERS` for
  the anchor at the default ref's head (a directory's owners are a file's
  in it) and did not write the note; 400 for a changeset note; 409
  (`cas_lost`) for a note not open, expired or stale (`retry: false`), or
  whose staleness could not be checked (`retry: true`); 404 unknown. An endorsed note is answered as it
  is renewed. Endorsing sets `expires` to `endorsed_at` plus 365 days.
- `notes_at` answers endorsed, then human, then agent notes, each newest
  first, before its cap. `CoordStore::unendorse_notes(id?, endorser?)`
  (default: no notes); `leep-server notes unendorse --id N | --by P`.
- `GET /v1/notes/{id}` takes `ref=` as the listing does. The answers of
  `POST /v1/notes` and `DELETE /v1/notes/{id}` carry no `stale`.
- `omitted` may hold `{section: "notes", reason: "bound"}` (notes
  unchecked past the budget, or the probe capped) or `reason: "timeout"`
  (checks out of time) beside the section's items.
- `POST /v1/notes/{id}/report` by a human owner of the anchor (as for
  endorsing) now hides a human or endorsed note too; `leep-server notes
  unreport` gives such a note back its life (none once endorsed, 365 days
  from `created` for a human note). `NoteChange::Report` gains `owner`.
- `ContextPack` gains `notes: [ContextNote]` (`#[serde(default)]`), after
  `duplicates`: `ContextNote {id: "note:N", bytes, note, kind, trust,
  endorsed_by?, stale?, principal, created, more?, untrusted:
  ContextNoteText {anchor, title, body?, paths?}}`. `endorsed_by` is
  present only while the endorsement holds; `more` says the title or body
  was cut or the body left out; `paths` are the pack's files below a
  directory note. Section quotas are now files 20%, owners 10%, history
  15%, in-flight 20%, ref health 5%, duplicates 20%, notes 10%; spare
  budget goes to ref health, in-flight, duplicates, notes, files, history,
  owners. `cut` and `omitted` may name `notes`.

## Notes: anchor candidates (additive API field, no persisted change)

- `AddNoteRequest` gains `at_candidates?: [rev]` (`#[serde(default)]`,
  omitted when empty, at most 4, 400 beyond). With no `at`, a path note is
  anchored at the first of `at_candidates`, the caller's session's target
  ref and the default ref that resolves and holds the path; a candidate
  that names nothing is skipped. An explicit `at` is still the only
  revision tried. `leep note add` without `--at` sends its working copy's
  target ref, then its base, so a note written after a land (which ends
  the session) is anchored on the author's ref, not the default ref.
- A path held by none of them is 400 (`invalid`), its message naming each
  revision tried and why (`your working copy`, `your session's target
  ref`, `the default ref`), never the path. A server older than this
  change ignores the field and keeps its old default.

## Notes: anchors where the writer is (schema v13, ADR 0115)

- `NoteAnchor.type` may be `planned`, `ref` or `review` besides `path` and
  `changeset`; `notes.anchor_type` stores the same words. A planned note
  has `at_changeset` and no `at_blob`; a ref note stores the ref name, `at`
  its head when written; a review note the request id in decimal, `at` the
  changeset it asks about. `NoteEntry` is unchanged.
- `GET /v1/notes` gains `anchor_ref=` and `review=`; `path=` also matches
  planned notes. `ref=` on `GET /v1/notes` and `GET /v1/notes/{id}` takes
  any revision (a ref is read as its head first).
- `leep note add` sends its target ref, then its base, in
  `at_candidates`; the MCP server sends the ref it last landed on, then
  that changeset.
- Migration 0013 (`note_anchors`): `CREATE INDEX notes_planned ON notes
  (repo_id, anchor, id) WHERE anchor_type = 'planned'`, on SQLite and
  Postgres. A server older than v13 refuses the database; a v13 server on
  an unmigrated database refuses to write the new anchor types.

## Events (new table, store trait, API, ADR 0099)

No changeset, tree or hash changed. Events are coordination state, never
read by a land. Added:

- The `events` table above (migration 0011). Rows are appended and
  deleted, never updated. `seq` orders them: an append commits in `seq`
  order (on Postgres under `pg_advisory_xact_lock(0x4c455654, 1)`; SQLite
  has one writer), gaps allowed, never reused (`AUTOINCREMENT` on SQLite).
  `paths` is a JSON array of at most 16 repository paths, folded into
  directories past that; `payload` a JSON object of `EventFacts`, plus
  `ref` for `ref.landed` (served under `untrusted`). The sequence is
  `CACHE 1` (Postgres), which the commit order relies on. No text
  an agent wrote is stored, paths aside. Kept 24 hours by default; the
  sweep deletes a prefix in `seq` order. Not backed up (ADR 0026): a
  restore clears the table.
- `CoordStore::append_events(&[NewEvent]) -> u64` (the highest `seq`
  given), `events_after(after, limit) -> Vec<Event>` (ascending),
  `events_bounds() -> EventBounds {oldest?, newest, epoch}` (`newest` the
  highest `seq` handed out and committed; 0 before the first) and
  `sweep_events(cutoff, limit) -> u64`, checked by `check_events_contract`
  (part of `check_coord_contract`). The calls have default bodies that
  answer `NotFound` (the sweep 0), as does a store whose schema predates
  0011.
- `GET /v1/events?after=&session=&paths=&kinds=&wait=` →
  `EventsResponse {events: [EventEntry], next, more}`. `after` and `next`
  are opaque cursors (`e<epoch>.<seq>` today; `e<seq>` is accepted); no
  `after` answers `next` at the
  tail and no events. `paths` and `kinds` repeat or take comma-separated
  values (at most 16 paths; an unknown kind is 400). `wait` is seconds,
  clamped to 0 to 30. At most 500 events or 256 KiB per answer; `more`
  says more are there now. An entry is `{cursor, kind, subject,
  principal, session?, created, facts: {state?, landed_as?, origin?,
  task?, note?, note_kind?, trust?, anchor_type?, superseded_by?},
  untrusted: {paths?, ref?}}`; `ref` only on `ref.landed`; `task` is the first 16 hex digits of the blake3
  hash of the session's task key. `kind` and every string in `facts` are
  words a client shows as they are when it does not know them, and new
  facts may come. A server without events answers 404.
- With `Accept: text/event-stream` the route answers a stream: one
  `event: <kind>` per event, `id: <cursor>`, `data:` the `EventEntry` as
  JSON; an `id:` line alone moves the reader's last id past events it
  filtered out; a comment every 15 s; the stream ends after 10 minutes,
  and after `event: reset` with `data: {"reason":"lagged"}` (the reader
  fell 64 events behind) or `{"reason":"cursor_expired","oldest":...}`.
  `Last-Event-ID` resumes, and wins over `after`.
- 410 `cursor_expired`: `CursorExpiredResponse`, an `ErrorResponse` with
  `oldest`, the cursor to read on from after resyncing. A cursor past the
  newest `seq`, or of another epoch (a restored or reset store), is
  answered the same.
- `Leep-Refused: events`: a waiting read (`wait` above 0, or a stream)
  past 10,000 waiters per server or 64 per principal (503, `Retry-After:
  1`).

## Index leases and bounded queries (additive, ADR 0058)

No table, column or stored encoding changed.

- **Index leases** are `leases` rows with `scope = 'index'`, `repo_id = 0`
  (index rows are shared by every repository), `name` the group's primary
  kind (`history-tree-v4`, `log-filter-v1`, `tree-trigrams-v2`) and `shard =
  0`, taken with a 15 s TTL and taken over 6 s after the last renewal.
  `meta` is a JSON object the holder rewrites on each renewal:
  `{"rate": <changesets a second over the last minute>, "backlog": <changesets
  its last pass derived>, "shards": 1}`; readers ignore fields they do not
  know and treat a missing or unreadable one as unknown. `address` is the
  holder's `--advertise-url` (informational), `protocol` is 1.
- **`last_merge-v1`** rows are now written with the changeset (same value as
  before); a changeset whose first parent has no row and is neither a merge
  nor a root, and whose grandparent's row is not known, is stored without
  one and the row stays derived lazily.
- **Request header** `Leep-Indexing: retry | stale-ok` on `GET /v1/log`,
  `/v1/last-change`, `/v1/blame` and `/v1/search`; unknown values count as
  absent. Servers that honour it list the ready feature `indexing-retry`.
- **503 answer** to a query whose index is too far behind: `Retry-After`
  (seconds, 1 to 30), `Leep-Indexing: kind=<group>; behind=<n>`, and the usual
  `ErrorResponse` with an optional `indexing: {kind, behind, retry_after_ms}`
  (omitted on every other error). `behind` is generations between the
  requested changeset and the newest indexed first-parent ancestor (for
  search, at most 64 are looked at).
- **Optional response fields** `answered_at` (changeset id) and `behind`
  (generations) on `LogResponse`, `LastChangeResponse`, `BlameResponse` and
  `SearchResponse`, present only when a `stale-ok` answer is for an older
  changeset than asked; `SearchStats.files_unindexed` (omitted when 0): files
  fetched to stand in for missing trigram rows. Successful indexed reads carry
  `Leep-Index-Scanned: <n>`, the changesets (files, for search) examined
  without index rows.
- Answers are the same with or without index rows: entries, order,
  `truncated` and whether `next` is given. Cursor text may differ, and search
  `stats` other than `files_considered`, `files_skipped` and `indexed`
  describe the work done (`blob_rows_derived` and `tree_rows_derived` are 0
  for a bounded search). A filtered log page now has `next` only when another
  match follows.

## Blob storage layout (leep-store)

- Filesystem: loose objects at `<root>/<hex[0..2]>/<hex[2..]>`, and packs in
  `<root>/packs/` (below)
- Object store: loose objects at `blobs/<hex[0..2]>/<hex[2..]>`, and packs
  under `packs/` (below, "Packs in an object store")

### Packs (filesystem store, ADR 0029)

A pack holds many objects in one immutable file. A store with no `packs/`
directory reads exactly as before; a store with packs reads loose objects
first, then packs. Hashes, `TreeNode`, the API and clients do not change.

| Path | Contents |
|---|---|
| `packs/<id>.pack` | the entries |
| `packs/<id>.idx` | the index; its presence publishes the pack |
| `packs/tombstones` | packed objects deleted by GC |
| `packs/retired` | packs replaced by a published pack, waiting out the fence before deletion (ADR 0080) |
| `packs/tombstones.lock`, `packs/repack.lock`, `packs/write.lock` | empty files, locked with `flock` (`write.lock`: shared by a `put_many` writing a pack, exclusive while a repack deletes unindexed packs; ADR 0068) |
| `packs/.tmp-*` | a write in progress, or garbage of a killed repack or pack write |
| `<shard>/.repack-<rest of hex>` | a loose copy a repack moved aside; a whole object |

A pack written by `put_many` (a land batch, ADR 0068) is an ordinary pack:
every entry a whole frame, in hash order, each index record's `modified`
the time of the write. The same objects packed within one second would make
the same id, so such a writer bumps every `modified` by one second until the
id is not published yet.

`<id>` is the lowercase hex BLAKE3 of the whole `.idx` file. The id is
therefore a function of the compressed bytes: the same objects packed by a
different zstd version, level or build get a different id, and a full repack
after a zstd upgrade rewrites every pack once. Nothing relies on the reverse;
one id names one set of bytes, which is all repack, backup and sync assume.
All integers are big-endian.

**`.pack`**: the 8 bytes `LEEPPAK1`, then the entries back to back with no
separators or padding. Each entry is one standard zstd frame (with its
content size, without zstd's checksum), either:
- *whole*: the object compressed alone; or
- *delta*: the object compressed with its base object's bytes as a raw-content
  reference prefix (`zstd --patch-from=<base>`). The base is another entry of
  the same pack, at a lower offset.

**`.idx`**: one of two layouts, told apart by the magic. Writers produce
`LEEPIDX2` (ADR 0038); readers accept both, because stores packed before
ADR 0038 hold `LEEPIDX1` indexes. Both list every object of the pack once,
in strictly ascending hash order.

`LEEPIDX2`:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `LEEPIDX2` |
| 8 | 8 | record count `n` |
| 16 | 8 | length of the `.pack` file in bytes |
| 24 | 32 | BLAKE3 of the whole `.pack` file |
| 56 | 8 | base modification time `t0` (signed unix seconds; the earliest in the pack) |
| 64 | 5 | field widths in bytes: offset `wo`, stored length `ws`, base `wb`, logical length `wl`, modification time `wm` |
| 69 | 3 | zero |
| 72 | 1024 | fanout: 256 u32, entry `b` = number of hashes whose first byte is at most `b` |
| 1096 | 32 × `n` | object hashes, strictly ascending |
| 1096 + 32`n` | `r` × `n` | records, the `i`-th for the `i`-th hash; `r = wo + ws + wb + wl + wm` |
| 1096 + (32 + `r`)`n` | 32 | BLAKE3 of all bytes before it |

Each record is five big-endian unsigned integers of the header's widths, back
to back:

| Field | Width | Value |
|---|---|---|
| offset | `wo` (1 to 8) | offset of the entry's frame in the `.pack` |
| stored length | `ws` (1 to 8) | length of the frame |
| base | `wb` (1 to 4) | 0 for a whole entry; for a delta, 1 + the rank (position in hash order) of its base's record |
| logical length | `wl` (0 to 8) | decoded length of the object |
| modification time | `wm` (0 to 8) | the object's modification time before it was packed, minus `t0` |

A writer picks each width as the fewest bytes that hold that field's largest
value in the pack (`wb` from `n`), and `t0` as the earliest modification
time. A width of 0 means the field is 0 for every record. A reader refuses
widths outside the ranges above, nonzero reserved bytes, a length other than
`1128 + (32 + r)n`, a fanout that does not count the hashes, `n` too large
for `wb`, a base past `n` or naming its own record, and a modification time
that overflows i64.

`LEEPIDX1` (read only):

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `LEEPIDX1` |
| 8 | 8 | record count `n` |
| 16 | 8 | length of the `.pack` file in bytes |
| 24 | 32 | BLAKE3 of the whole `.pack` file |
| 56 | 96 × `n` | records, strictly ascending by hash |
| 56 + 96`n` | 32 | BLAKE3 of all bytes before it |

Each 96-byte record:

| Offset | Size | Field |
|---|---|---|
| 0 | 32 | object hash (its address in the store) |
| 32 | 8 | offset of the entry's frame in the `.pack` |
| 40 | 8 | length of the frame |
| 48 | 8 | logical (decoded) length of the object |
| 56 | 32 | base object hash, or 32 zero bytes for a whole entry |
| 88 | 8 | the object's modification time before it was packed (signed unix seconds) |

A reader of either layout checks the magic, the trailing checksum, the order,
that every frame lies inside the pack after its magic, that every base is
another entry of the same pack at a lower offset (so chains end), and that
the `.pack` has the recorded length and magic. It
decodes a delta chain iteratively (the writer caps chains at 63 deltas
over a whole frame, 32 before ADR 0101; readers refuse to decode more than
256 frames for one object, 64 before ADR 0101, so every reader since ADR
0029 reads what a writer of ADR 0101 writes) and checks every decoded object against its address:
`BLAKE3(bytes)` for a file blob, `Hash::of_object("tree-v1", bytes)` for a
tree node. Any failure is `Error::Storage`.

Listings report a packed object with its logical size and the recorded
modification time, so a packed and an unpacked store list identically (the
backup copy compares sizes, ADR 0026) and GC's grace window is not reset by a
repack.

**`tombstones`**: append-only text, one line per deleted packed copy:
`<pack id hex> <object hash hex>\n`. A final line without its newline (a
torn append) is ignored, as is any malformed line; the next append cuts a
torn line off first, under the lock, so the two cannot run together. A tombstone hides only the
copy in the pack it names; a loose copy of the same hash is always served.
Appends and rewrites hold an exclusive lock on `tombstones.lock`; a full
repack rewrites the file (temp file, fsync, rename) keeping only lines whose
pack still exists, and removes it when none remain.

**`retired`** (ADR 0080): append-only text, one line per retired pack:
`<pack id hex> <unix seconds>\n`, the second field when the pack was
retired. A final line without its newline is ignored, as is any malformed
line; a pack named twice counts from its earliest time. Only a holder of
`repack.lock` writes it: a repack appends the packs it replaced (fsync, and
a directory fsync when it creates the file) after the replacing pack's index
rename and directory fsync, so every live object of a retired pack is in a
published pack. Pack ids are content hashes, so a merge can write a pack
the record already names (inside its fence); that repack rewrites the file
without the published pack's line instead of appending, so a published
replacement is never retired. A repack's cleanup or a sweep rewrites it (temp file,
fsync, rename) keeping only lines whose pack still has its index, and
removes it when none remain. Readers read it before `tombstones` and the
directory listing, skip the packs it names for reads and merge planning
(they stay in the view, so a GC delete still tombstones them), and include
its stamp (length, modification time, inode) in the pack-set stamps of ADR
0070. A retired pack is deleted (index, directory fsync, pack) only by a
holder of `repack.lock`, and only once `<unix seconds>` plus the fence has
passed. Servers before ADR 0080 ignore the file.

**Publishing.** A repack writes `.tmp-*.pack`, fsyncs it, renames it to
`<id>.pack`, then does the same for `<id>.idx` and fsyncs the directory after
each rename. The index rename publishes. A `.pack` with no `.idx` is garbage.
Replaced packs are retired, then, after the fence, removed index first. A
failed write deletes its temp file; one left by a killed process, and a
`.pack` with no `.idx`, are deleted by the next sweep (at server start, by
the background repack, and by `leep-server repack`).

### Packs in an object store (ADR 0040)

The same `.pack` and `.idx` bytes and ids as the filesystem store, at the
same names relative to the bucket. Locks and the append-only tombstones file
are replaced:

| Key | Contents |
|---|---|
| `packs/<id>.pack` | the entries, uploaded first (a multipart upload, visible only when complete) |
| `packs/<id>.idx` | the index, uploaded after the pack; its presence publishes the pack |
| `packs/tombstones/<pack id>/<object hash hex>` | empty; the object's copy in that pack is deleted |
| `packs/repack.lease` | text: `leep repack lease\nholder <id>\nexpires <unix seconds>\n`; present while a repack runs |
| `packs/.gen` | text: `<pack id> <process nonce> <counter> <unix nanoseconds>\n`; the pack-set stamp (ADR 0070), rewritten, last writer wins, by every writer after it publishes, retires or deletes packs (a `put_many` pack, a repack's publish, its retirement and its deletes, a sweep's deletes, a pack-file copy of an index). Readers compare its whole contents, never its etag, and list `packs/` again when they change. Absent in a bucket only older servers wrote |
| `packs/.retired` | text: the lines of the filesystem's `packs/retired` (ADR 0080), rewritten whole (buckets cannot append) only by the lease holder, with a conditional PUT (`If-Match` on the etag it read, `If-None-Match` when absent; retried on a conflict after the lease is checked), after the replacing index is uploaded and before the `packs/.gen` write that announces it. A repack that publishes a pack whose id the record names removes that line in the same write. Left empty, not deleted, when no line remains (a delete cannot be conditional). Readers GET it after `packs/.gen` and before listing `packs/`. Absent in a bucket no repack of ADR 0080 or later wrote |

A tombstone hides only the copy in the pack it names, and a loose copy of
the same hash is always served, as on the filesystem. Readers ignore keys
under `packs/` they do not recognise. The lease is created only if absent
and replaced only if its etag is the one its holder last wrote; once its
expiry has passed another repack may take it over. A `.pack` with no `.idx`
is garbage. Replaced packs are retired, then, after the fence, removed
index first, then their tombstones and their `.retired` lines.
A writer that publishes a pack without rewriting `packs/.gen` (a server
before ADR 0070) leaves readers that saw the stamp finding the pack only at
their next full listing (5 s) or through an exact read; the stamp never
names a pack, so its contents need no compatibility.

Golden bytes: `leep-store` asserts a fixed `LEEPIDX2` index's bytes and id
(`pack::tests::index_golden_bytes`), decodes fixed `LEEPIDX1` bytes with
their id (`idx1_golden_bytes_decode`), decodes fixed whole and delta frames
(`frame_golden_bytes_decode`), and reads a pack written by hand from this
layout with an index of each kind (`pack_tests::hand_written_pack_reads`).
A new layout needs a new magic (`LEEPPAK2`, `LEEPIDX3`) that old readers
refuse, and readers must keep reading the earlier ones.

## Garbage collection (no format change)

ADR 0008 adds `BlobStore::list_page` and `delete` and `MetaStore::list_changesets`.
These are trait additions only: no encoding, hash, SQL schema or blob layout
changed. Listings walk the existing layouts: filesystem shard directories and
object-store `blobs/<hex[0..2]>/` prefixes in hash order, and
`SELECT id FROM changesets ORDER BY id` (byte order) for metadata. Blob
modification time is the file mtime or object `LastModified`; a repeated `put`
refreshes it.

## Verify and repair (new `MetaStore` methods, no format change)

ADR 0025 adds `MetaStore::list_derived` and `delete_derived_kind`. They are data
operations on the existing `derived` table, not a schema change: `list_derived`
is `SELECT key, value FROM derived WHERE kind = ? AND key > ? ORDER BY key LIMIT ?`
(a range scan of the primary key `(kind, key)`, an empty `after` sorting below
every 32-byte key), and `delete_derived_kind` is
`DELETE FROM derived WHERE kind = ? AND key IN (SELECT key FROM derived WHERE kind = ? LIMIT 10000)`
repeated until it removes nothing (on Postgres, since ADR 0042,
`DELETE FROM derived WHERE ctid = ANY(ARRAY(SELECT ctid FROM derived WHERE kind = $1 ORDER BY key LIMIT 10000))`,
which no statistics can turn into a nested loop). No encoding, hash, index, table or `/v1`
shape changed, and `verify` and `repair` are not part of the HTTP API.
`verify` lists every kind to check it; `repair` rewrites or drops only the kinds
that history can regenerate, and refuses the rest (ADR 0025).

ADR 0052 adds `MetaStore::count_derived` (`SELECT count(*) FROM derived WHERE
kind = ?`) and `delete_derived_step`, which replaces the loops above as the way
backends delete; `delete_derived_kind` is now a provided method over it. A
large drop walks the table in physical order, on Postgres
`DELETE FROM derived WHERE ctid >= $2::tid AND ctid < $3::tid AND kind = ANY($1)`
with index paths switched off for the statement, on SQLite
`DELETE FROM derived WHERE rowid >= ? AND rowid < ? AND +kind IN (...)`; a
small one runs the key-order batch from a cursor (`key > $after`). The cursor
passed between steps is in memory only and never stored. No table, index,
encoding or `/v1` shape changed.

`MetaStore::estimate_derived` returns a `RowCount { rows, exact }` for
`upgrade-index`'s plan. The default is `count_derived`. Postgres counts up
to 100,000 rows (`SELECT count(*) FROM (SELECT 1 FROM derived WHERE kind = $1
LIMIT 100000)`), and past that multiplies `pg_class.reltuples` of `derived`
by the kind's frequency among `pg_stats.most_common_vals` of `kind`. If the
kind is missing from the statistics it counts. `rows` is 0 only when there
are none. Nothing is stored.

## Batched reads (new `MetaStore` methods, no format change)

ADR 0030 adds `MetaStore::get_changesets` and `get_derived_many`. They read the
existing tables: Postgres runs `SELECT id, data FROM changesets WHERE id = ANY($1)`
and `SELECT key, value FROM derived WHERE kind = $1 AND key = ANY($2)`, SQLite
the same with `IN (...)` of at most 500 distinct keys per statement. Changeset
rows are decoded and checked against their id as in `get_changeset`. No
encoding, hash, index, table or `/v1` shape changed.

## Batched writes (new `MetaStore` methods, no format change)

ADR 0031 adds `MetaStore::put_derived_many` and `put_changeset_with_derived`.
They write the existing tables with the existing encodings. Postgres runs
`INSERT INTO derived (kind, key, value) SELECT * FROM UNNEST($1::text[],
$2::bytea[], $3::bytea[]) ORDER BY 1, 2 ON CONFLICT (kind, key) DO UPDATE SET
value = excluded.value`, and for a changeset with rows the same statement
behind `WITH c AS (INSERT INTO changesets (id, data) VALUES ($1, $2) ON
CONFLICT DO NOTHING)`, so either is one atomic statement. Rows repeating a
`(kind, key)` are reduced to the last one first, and the `ORDER BY` gives every
batch the same row lock order. SQLite runs the single-row statements inside one
transaction. The rows a new changeset is stored with (`root_tree`,
`generation`, `skiplist`, and `rebased-origin-v1` or the git mapping kinds) are
byte-identical to what the derived kinds and the old writes produced. No
encoding, hash, index, table or `/v1` shape changed.

## Chained ref moves (new `MetaStore` method, no format change)

ADR 0032 adds `MetaStore::cas_ref_logged_chain(name, expected, steps)`, which
group commit of lands uses. It writes the existing `refs` and `ref_log` tables
with the existing encodings: one conditional update of `refs` to the last
step's target, then (after the Postgres advisory lock, as for
`cas_ref_logged`) one multi-row `INSERT INTO ref_log` whose rows are listed in
step order, so `seq` increases along the chain and each row's `old_target` is
the previous row's `new_target`. A reader of the log sees the same rows as for
the same moves made one swap at a time. No `/v1` shape changed.

## Short changeset ids (new endpoint and `MetaStore` method, no format change)

ADR 0035 adds `GET /v1/resolve-prefix/{prefix}` with two response types:
`ResolvePrefixResponse` `{"id"}` (200, one match) and
`AmbiguousPrefixResponse` `{"error", "candidates", "truncated"}` (400, several
matches, at most 10 candidates in ascending order; a superset of
`ErrorResponse`). No match is 404; a prefix that is not 4 to 64 hex digits is
400 with `ErrorResponse`. `MetaStore::changesets_with_prefix(prefix, limit)`
reads the existing `changesets` table: `SELECT id FROM changesets WHERE id >= ?
AND id <= ? ORDER BY id LIMIT ?`, the bounds being the prefix padded with
`0x00` and `0xff` bytes (`leep_core::prefix::IdPrefix`). No encoding, hash,
index or table changed, and no existing `/v1` shape changed.

## Revision suffixes (additive meaning of `/v1/resolve`, ADR 0064)

`GET /v1/resolve/{rev}` accepts git-style `~N` and `^N` steps after the base
it always took. A `rev` without `~`, `^` or `@{` resolves exactly as before.
One with them used to be 404; it is now 200, 404 (walk past a root, missing
Nth parent) or 400 (malformed suffix, reflog syntax). No type, field or
encoding changed. The whole string is tried as a ref name first.

## Revisions in log and changeset paths (additive meaning, ADR 0082)

`GET /v1/log/{id}` and `GET /v1/changesets/{id}` take, besides a full id, a
revision as `/v1/resolve/{rev}` does, with `/` percent-encoded as `%2F`. A
64-hex id behaves exactly as before (no existence check is added). Anything
else used to be 400; it now resolves (200, or 404 for an unknown or
unwalkable revision, 400 for a malformed suffix). The answer is the body the
id would get plus a `Leep-Resolved: <id>` response header; a log cursor
belongs to the query on that id, so later pages are asked for by it. The
three read endpoints also send `Server-Timing`, which is diagnostic and not
a contract. No type, field or stored byte changed.

The CLI's machine-wide cache (`$LEEP_CACHE_DIR`, default
`~/.cache/leep/objects`) gains `changesets/<2 hex>/<62 hex>`: the JSON of a
`ChangesetInfo` as the server answered it, read only when its changeset
hashes to the file's id. Older clients ignore the directory.

## CLI cache lock and working copy registry (additive, `leep cache`)

The CLI's cache directory gains two entries. `.lock`, an empty file every
command locks shared (`flock`, `LockFileEx` on Windows) from its first use
of the cache until it exits, and `leep cache prune` locks exclusive.
`worktrees/<64 hex>`, one file per working copy: its root path as UTF-8, no
newline, the name being the blob hash of that text; its mtime is the last
command run there. Object and changeset files keep their layout; their mtime
now means "last used" (refreshed at most hourly on read). Older clients
ignore both entries and take no lock.

## Explicit ref creation on land (additive API field, ADR 0036)

`LandRequest` gains the optional `create` (`true`, `false` or absent; omitted
when unset). Absent means what it always meant: a missing `target_ref` is
created. `false` turns a land onto a missing ref into a 404 containing
`does not exist and the land may not create it`. Old clients never send the
field and old servers ignore it, so neither side's behaviour changes until
both are new and the client asks. No response shape, stored object or table
changed.

## Land ids (additive API field and ref log columns, ADR 0057)

`LandRequest` gains the optional `land_id`: a string of 32 to 64 lowercase
hex digits (16 to 32 bytes), omitted when unset. Anything else is 400. A
land carrying an id whose land `target_ref` already recorded answers with
that land's `Landed` result and moves nothing; if the recorded land was of
another changeset it is 400 (`land id ... already landed ...`). Old clients
never send it and old servers ignore it. `ReadyResponse` (`GET /v1/ready`)
gains `features`, a list of strings omitted when empty and absent from older
servers; a server that records land ids lists `land-id`. No other response
shape changed.

Stored as above ("SQL schema", migration 0005). `MetaStore` gains
`find_lands(name, ids)`; `RefUpdateContext` gains `land`, which
`cas_ref_logged` and `cas_ref_logged_chain` store with the entry, refusing a
taken id with `Conflict` and a land id on a delete or twice in one chain with
`Invalid`. No changeset, tree, hash or derived encoding changed.

The CLI's `.leep/state.json` gains the optional `pending_land` (`changeset`,
`target_ref`, `land_id`), present only while a land waits for a final
answer; older CLIs ignore it.

It also gains the optional `materializing` (a changeset id), saved before a
checkout's first write and removed once its base is recorded. While it is
present, `status`, `commit` and the commands that need a clean working copy
refuse until `leep checkout <id>` finishes the move. Absent means none, so a
state file without it loads as before; an older CLI ignores it.

Saved with it, the optional `materializing_for` names the command the move
is part of: `command` (`switch`, `sync`, `land` or `checkout`) and, for a
switch, `target_ref`, the ref it moves the working copy to. The refusal
then names that command and the line that finishes it, and finishing a
switch, by `leep switch REF` again or by `leep checkout <id>`, `sync` or
`land`, moves the working copy to that ref as the switch would have. It is
removed with `materializing`. Absent (a file an older CLI wrote) means not
known, and the refusal reads as before; an older CLI ignores it. `status`
no longer refuses while a write was cut off (`materializing` set, or a cut-off
`overlaying`): it lists the changes, with the refusal as a note above them
(`cut_off` in `--json`: `message`, `hint`, `note`).

Each `left_behind` entry gains the optional `unsettled` (true, else absent):
the entry was saved before the server was asked whether anything still
reaches the commit, and not answered yet. `leep branch --left` asks again,
then removes the mark, or the entry when something reaches the commit. An
older CLI ignores the mark and drops it when it saves the state, and lists
the entry as left behind, checking it as any other.

`RefLogEntry` (`GET /v1/reflog`, `GET /v1/reflog/{name}`) later gained the
optional `land_id` (the same lowercase hex as `LandRequest.land_id`) and
`land_changeset` (a changeset id), read from the columns above. Both are
omitted when the move carried no land id, so entries without one serialize
exactly as before, and older servers never send them. `RefLogEntry` is JSON
on the wire and SQL columns at rest; it is not hashed and not encoded with
postcard, and backups already carried the columns (`SnapLogRow`), so no
stored format changed.

## Stored `clean` blobs of a land conflict (`land-clean-blobs`)

`GET /v1/ready` lists `land-clean-blobs` in `features`: every blob a
`LandResponse::Conflicts` names in `clean` is stored before the answer. An
older server could name merged text it had only staged in memory, so a
client that applied `clean` from it could hit `missing blob`. No `/v1`
field, stored object or encoding changed.

## Batched blob download (new endpoint and wire framing, ADR 0111)

`POST /v1/blobs/batch` takes JSON `BlobBatchRequest { hashes, max_bytes }`
(`max_bytes` optional, omitted when unset) and answers
`application/octet-stream` framed by `leep_core::blob_batch`, version 1:

| Part | Bytes |
|---|---|
| version | `0x01` |
| blob record | `0x01`, hash (32), length (`u64` big-endian), the blob's bytes |
| missing record | `0x02`, hash (32) |
| end record | `0x00`, record count (`u32` big-endian); nothing may follow |

Records follow the order of `hashes`, each hash at most once; a hash with no
record was not reached within the byte budget. A decoder refuses the whole
answer on any framing fault (another version, an unknown tag, a cut record,
a count that does not match, trailing bytes, a hash twice). Golden bytes
are asserted in `blob_batch::tests::golden_bytes`. A new layout gets a new
version byte; servers answer version 1 only. `GET /v1/ready` lists
`blob-batch` in `features`. Nothing stored and no existing endpoint or field
changed; older clients never call it and the CLI asks only servers listing
the feature.

### Version 2: zstd records (ADR 0148)

`BlobBatchRequest` has an optional `encodings` (a list of names, omitted
when empty; a server ignores names it does not know). A server that lists
`blob-batch-zstd` in `features` answers a request naming `zstd` in version 2:

| Part | Bytes |
|---|---|
| version | `0x02` |
| blob, missing and end records | as in version 1 |
| zstd record | `0x03`, hash (32), blob length (`u64` big-endian), frame length (`u64` big-endian), one zstd frame |

A `0x03` record in a version 1 answer is an unknown tag. The frame must be
exactly one zstd frame that needs a window of at most 8 MiB (window log 23,
`ZSTD_WINDOW_LOG_MAX`) and unpacks to exactly the blob length, with
nothing after it (`blob_batch::unpack`). A client drops a record that
fails this, and only that record, and fetches its blob with
`GET /v1/blobs/{hash}`, which is unchanged and always raw. The server packs
blobs of 128 bytes or more at level 1, and sends raw what would not save
a twentieth. The byte budget counts raw bytes. Golden bytes are asserted
in `blob_batch::tests::golden_bytes_of_version_2`. Uploads stay version 1.
Nothing stored changes; an old client never names `zstd` and gets version 1.

## Batched blob upload (new endpoint, ADR 0134)

`POST /v1/blobs/upload` takes a body declared `application/octet-stream`
(another type is 415, as for a blob `PUT`) in the framing above (version 1) with blob records only, at most
`MAX_BLOB_UPLOAD_BATCH` (1024) of them and `MAX_BLOB_UPLOAD_BATCH_BYTES`
(8 MiB) or `--max-blob-bytes`, whichever is smaller, in all. A `missing`
record is refused, as is every fault the download decoder refuses
(`blob_batch::decode_upload`); a body with no records is valid. Each
blob's bytes must hash to its hash, and one that does not refuses the
whole batch before anything is stored. The answer is JSON
`BlobUploadResponse { stored }`. `GET /v1/ready` lists
`blob-upload-batch` in `features`. Nothing stored and no existing
endpoint or field changed; older clients never call it and the CLI sends
batches only to servers listing the feature.

## Submit (new endpoint, ADR 0150)

`POST /v1/submit` takes a body declared `application/octet-stream` (another
type is 415), framed by `leep_core::submit`, version 1:

| Bytes | What |
|---|---|
| 1 | version, `0x01` |
| 4 | length of the changeset, big-endian `u32` |
| that many | the changeset as JSON, as `POST /v1/changesets` takes it |
| 4 | length of the land, big-endian `u32`; 0 lands nothing |
| that many | the land as JSON: the fields of `LandRequest`, and `stop_on_notices` (optional, default false) |
| the rest | the files, as `POST /v1/blobs/upload` takes them (above); a batch with no records is valid |

At most `MAX_SUBMIT_BYTES` (1 MiB), `--max-blob-bytes` or
`--max-json-body-bytes` in all, whichever is smallest. The land's
`changeset` must be the id of the body's changeset, and every file must be
content it names, else 400 with nothing stored. Files the server has
already may be left out. The answer is JSON `SubmitResponse { files,
changeset, notices, stopped, land }`, `land` being the `LandAnswer` of
`POST /v1/land`, absent when nothing was to land or a notice stopped it. A
refusal after something was stored has the status, code, headers and body
of the request it stands for, and `submitted { files, changeset, notices }`
beside them; older clients of the separate endpoints never see it. Golden
bytes are asserted in `submit::tests::golden_bytes`. `GET /v1/ready` lists
`submit` in `features`. Nothing stored and no existing endpoint or field
changed; a client submits only to a server that lists the feature.

## Land check (new endpoint, ADR 0060 section 3)

`POST /v1/land/check` takes JSON `LandCheckRequest`: the fields of
`LandRequest` (`changeset`, `target_ref`, `create`, `land_id`), and an
optional `squash { changeset, tip }`, the full changeset of a squash that
is not stored, whose id must be `changeset` (else 400). It answers
`LandAnswer` as `POST /v1/land` would on the ref's head now, with
`attempts: 0`, and lands, stores and moves nothing. A `landed` copy is the
one the land would make and is not stored, nor is the merged text a
conflict's `clean` names. `moved` and `skipped` are as for a land;
`notices` is always absent. Refusals have the land's statuses and codes
(scopes, policy, tag, `green/`, missing ref, `land_id_reused`); a squash
whose claim does not hold is 400 as `POST /v1/changesets?squash_of=` is,
unless the token may not land on the ref: that 403 comes first, whatever the
body holds. It needs a write token and is the `land_check` read class: 503 `unavailable`
with `Retry-After` and `Leep-Refused: read-class` when the class is full.
`GET /v1/ready` lists `land-check` in `features`. Nothing stored and no
existing endpoint or field changed; a client checks only on a server that
lists the feature, and never lands instead.

Additive, ADR 0060 amendment of 2026-12-27: the request may carry
`conflicts_first: true` (absent when false), and a conflicts answer to
such a request may carry `refused: {code, error}` (absent otherwise).
`GET /v1/ready` then lists `land-check-conflicts-first`. A request
without the field gets the answer it got before, byte for byte; an older
server ignores the field and answers the plain check.

## Landed copies (new endpoint, ADR 0135)

`POST /v1/landed-copies` takes JSON `LandedCopiesRequest { onto, changesets }`
(at most `MAX_LANDED_COPIES`, 1,024, else 400) and answers
`LandedCopiesResponse { copies }`: one entry per asked changeset, in order,
the id of its server copy in `onto`'s history or `null`. It needs a write
token, as `/v1/rebase` does (403 for a read token). A 404 when `onto` or an
asked changeset is unknown; as for a land, a 400 when a copy's chain of
copies is too long to follow and a 500 when a `rebased-origin-v1` row on it
does not decode. `GET /v1/ready` lists `landed-copies` in
`features`. It reads the existing `rebased-origin-v1` rows only; nothing
stored and no existing endpoint or field changed. Older clients never call
it, and the CLI asks only servers listing the feature. `sync --json` and
`rebase --json` gain a `skipped` array (`{commit, landed_as?, reverted_by?, why}`).

## Land answer: `moved` and `skipped` (additive fields, ADR 0135)

A landed `POST /v1/land` answer (`LandAnswer`) gains two optional fields,
both absent when not known: from an older server, and after a move of an
earlier attempt whose outcome was unknown.

- `moved` (bool): the land this answer describes moved the ref. An answer
  rebuilt from a land id's record (ADR 0057) is `true`, though the request
  that got it changed nothing; such an answer has no `skipped`, as the
  record keeps none.
- `skipped` (array of `LandSkip { changeset, reason, evidence? }`, oldest
  first): the changesets of the stack the land left out, each with the
  changeset in the ref's history that the reason names. `reason` is an open
  snake_case string: `original_in_history` (a server copy whose original
  is in the history), `copy_in_history` (an empty server copy whose
  original landed as `evidence`), `already_landed` (the history holds
  `evidence`, a copy of the land's top: an earlier land of the stack). For
  `already_landed` the list is not the full list: only the top is named,
  as the server did not look at the members below one by one. Absent when
  a member clashed with the head alone while the whole stack, without the
  members left out, came out empty against it: the ref moves to one empty
  copy of the top, and which members that folds in, or which above the
  clash were left out, is not known one by one. A reason a
  client does not know reads as `other`, so one added later never breaks
  an answer.

The fields only report: what lands is decided as before. Nothing stored
changes; the answer is never persisted. A forwarded land (ADR 0056) is
relayed as the lease holder's body, fields included.

## Fenced garbage collection (new derived kinds, no other format change)

ADR 0012 adds the three GC kinds in the table above (`blob-claim-v1` already
existed under ADR 0008 with the same encoding). All use the blob hash as the
key and fixed-width big-endian integers, so rows are readable without postcard.
A blob is condemned iff `condemned > rescue` (a missing rescue row counts as
less than any condemnation). Collect deletes a deleted blob's condemnation,
rescue, doom and doom-seen rows 30 days after the delete, and condemn deletes
claims older than its grace plus fence (ADR 0012 "Pruning" and "Pruning
claims"); a new condemnation of
the same blob is written strictly later than the previous one. Golden bytes are
asserted in `leep-derive` (`row_encodings_are_stable`); changing an encoding
means a new kind name (`-v2`).

`/v1` wire shapes are unchanged: a condemned blob is reported by
`POST /v1/blobs/missing` as missing, and `POST /v1/changesets` answers 400
"missing blob" for it, exactly as for an absent blob. `PUT /v1/blobs/{hash}`
may answer 408 (request timeout) or 409 (blob being collected, retry). New
server flag `--request-timeout` / `LEEP_REQUEST_TIMEOUT`.

## Changeset garbage collection, phase 1 (new column, derived kinds and `MetaStore` method, ADR 0059)

Persisted: `changesets.stored_at` (migration 0007 above) and the derived
kinds `cs-condemned-v1`, `cs-rescue-v1`, `cs-doom-v1`, `gc-fence-active-v1`
and `cs-reach-v1` in the table above. The first three have exactly the
encodings and rules of their `blob-*-v1` counterparts (ADR 0012), keyed by
changeset id: a changeset is condemned iff `condemned > rescue`. Golden
bytes are asserted in `leep-derive` (`cs_row_encodings_are_stable`).
`MetaStore` gains `changesets_stored_at(ids)`, whose default is an error
(like `find_lands`), so a wrapper that does not forward it fails loudly. A
backend implements `supports_stored_at()` beside it, true once its schema
records the times, and a wrapper forwards both: a caller with another way
(the derived segment compactor reads the changesets) asks it, not the error.

Wire: `GET /v1/ready` lists `changeset-rescue` in `features` (a server that
rescues condemned changesets before writing anything that names them). A
keyed `POST /v1/land` whose changeset is not stored is answered from its
land id record, when there is one, with the `Landed` it got the first time,
instead of 404. A land batch that runs past 60 s answers its lands 409
(retry). No `/v1` field, `Changeset`, `TreeNode`, hash or other encoding
changed.

## Changeset garbage collection, phase 2 (derived kind and `MetaStore` methods, ADR 0059)

Persisted: the derived kind `cs-tombstone-v1`, keyed by a deleted
changeset's id: the deletion time (unix seconds, 8-byte big-endian `i64`,
the sweep host's clock), then the changeset's root tree hash (32 bytes)
when it had a `root_tree` row. The sweep writes it before the delete and
drops it after `--tombstone-retention`. `MetaStore` gains
`delete_changesets(ids, kinds)` (one transaction: the changesets and their
rows of `kinds`) and `delete_derived_keys(kinds, keys)`; both default to an
error, so a wrapper that does not forward them fails loudly. Changesets
deleted by the sweep read as not found; a client may store one again.

Values of `gc-mark-v1` and `cs-reach-v1`: a present row counts whatever it
reads (ADR 0033, amended), so a damaged value keeps rather than frees.
Since ADR 0103 GC marks are written as segments (blobs starting with
`leep:gc-mark-segment-v1\0`) named by the `gc-mark-segments-v1` manifest, not as `gc-mark-v1` rows.

The lease table gains the scope `gc` (name `store`, repository 0) for one
GC at a time. No schema, `/v1`, `Changeset`, `TreeNode` or hash change.

## GC mark segments (new derived kind, blob-store object and store feature, ADR 0103)
GC marks move from `gc-mark-v1` rows to immutable segments, blobs in the
blob store whose bytes start with `leep:gc-mark-segment-v1\0`, named by the
one `gc-mark-segments-v1` row
(bytes in the table above). No schema, `/v1`, `Changeset`, `TreeNode` or
hash change. Rules a reader and a writer follow:

- A segment is written and made durable before any manifest names it, and
  each holds a post-order prefix of one run's marks; so every prefix of the
  live list (plus the `gc-mark-v1` rows while `rows_retired` is clear) is
  closed. A reader trusts the longest prefix it can read in full: a segment
  that is missing, or whose bytes fail the address, version, length or
  ascending check, ends it.
- Lookups are exact. Nothing approximate (Bloom filters) may stand in for a
  segment: a false mark on a tree node condemns its subtree.
- Only adjacent live segments merge, newest first. A full mark, or a run
  that read a manifest that does not decode, replaces the list with its own
  segments (named only at its end) and sets `rows_retired`.
- Every write of the manifest row is a compare-and-swap against the bytes
  its writer last read or wrote (no row is a valid expected state); a
  writer that loses it stops.
- Segments no longer live stay stored until blob GC collects them like
  orphans; live ones are never condemned.
- Store feature `gc-mark-segments` (ADR 0055) is recorded by
  `gc --retire-mark-rows` before it deletes any `gc-mark-v1` row.

## Derived segments (new derived kind, blob-store objects and store feature, ADR 0104)
`skiplist` and `history-tree-v4` values may live in immutable segments in
the blob store, an index blob and a data blob each, named by the one
`derived-segments-v1` row of family `changeset-v1` (bytes in the table
above). The kinds, their keys and their values do not change; a segment is
a lossless container of values read from rows. No schema, `/v1`,
`Changeset`, `TreeNode` or hash change. Rules a reader and a writer follow:

- A read of either kind asks the database first; a row wins. For a miss, a
  reader looks in the live segments, newest first, among those whose column
  mask has the kind's column, and only then declares the row missing, after
  reading the manifest again if its copy is older than 60 s.
- Values come back as a row read gives them: `skiplist` byte for byte,
  `history-tree-v4` as part 0 with its checksum computed from the key and
  the bytes, uncompressed (the same part by ADR 0045's definition).
- A segment holds only values read from rows and checked as their kind. Its
  blobs are durable before any manifest names them. A blob read is checked by
  address, prefix, version, nonce and structure; one that fails, or is not
  stored, reads as missing rows (derive again), never as a value.
- Every write of the manifest row is a compare-and-swap against the bytes
  its writer last read or wrote, under the `maintenance/derived-segments`
  lease; a writer that loses it stops.
- A row is deleted only in `--derived-segments retire`, after the store
  feature `derived-segments` is recorded, at least 10 minutes after the
  segment holding its value was published, and only if equal to that value.
- Segments merged away stay stored until blob GC collects them like orphans;
  live ones are never condemned. Column numbers, once given, never change;
  new kinds take new numbers (and hash-keyed ones a new family).

## Derived segment families (ADR 0105)
Family `changeset-v2` (number 2, manifest key
`Hash::of_object("derived-segment-family", "changeset-v2")`) holds
`generation`, `last_merge-v1`, `root_tree` and `log-filter-v1` in columns
1 to 4 (row bytes in the table above). `changeset-v1`'s bytes do not change.
Rules beyond ADR 0104's:

- A `changeset-v2` index may name a column the reader does not know: it is
  ignored for reads (its blocks are bounds-checked from the index, never
  parsed), a segment holding one is never merged, and `repair drop` and a
  pass never clear or drop it for that reason (a newer binary owns it). In
  `changeset-v1` an unknown column is damage, as ADR 0104 binaries read it.
  Another index or data version, a column number of 64 or more, another
  framing inside a known column, or a new family are protected only by a
  store feature the writer records first.
- Before the first `changeset-v2` row is deleted the store feature
  `derived-segments-2` is recorded, only by a server that names the family
  in `--derived-segments-retire-families` or finds the feature recorded;
  `build` records nothing.
- A segment's rows are not deleted while either of its blobs carries a
  `blob-condemned-v1` row.
- A merge leaves out keys whose changeset is not stored, asked of the
  changesets (a `changeset-v2` segment may still hold a swept changeset's
  generation).
- Blob GC lists every `derived-segments-v1` row: a row that does not decode,
  a newer binary's, or one whose key is not a known family's stops it.
- Equality before a delete is byte equality for every `changeset-v2`
  column (a `log-filter-v1` row over the side budget is one of several
  right supersets, so only the same bytes may go).

## Derived segments of the code search rows (ADR 0106)
Family `content-v1` (number 3, manifest key
`Hash::of_object("derived-segment-family", "content-v1")`) holds
`blob-trigrams-v2`, `blob-trigrams-keyframe-v2`, `tree-trigrams-v2` and
`tree-trigrams-keyframe-v2` in columns 1 to 4, verbatim (row bytes in the
table above). Kinds, keys and values do not change. Rules beyond ADR 0104
and 0105's:

- It tolerates unknown columns as `changeset-v2` does.
- A writer seals a `blob-trigrams-v2` or `tree-trigrams-v2` row only while
  the search row retention keeps it live (its blob or tree is below a head
  current now or within the writer's `--search-retention`, every row when
  retention is off), and every keyframe row. A merge may leave out a key
  retention no longer keeps (never a keyframe), and rewrites a segment of
  which a third or more of the values are such keys. A key left out reads
  as missing and is derived again.
- Equality before a delete: a `blob-trigrams-v2` row and a segment value
  are equal when they stand for the same trigram set, a `tree-trigrams-v2`
  row and value when they stand for the same filter, each patch applied to
  its keyframe as any read finds it (a row, or a live segment's value);
  byte-identical values are equal, and otherwise a patch whose keyframe
  is not found is never equal (the row stays).
  Keyframes compare by bytes.
- Before the first `content-v1` row is deleted the store feature
  `derived-segments-3` is recorded, only by a server that names the family
  in `--derived-segments-retire-families` (or `all`) or finds the feature
  recorded; `build` records nothing.
- Writers' choices, any value reads: blocks of about 512 KiB of rows at
  zstd level 17, data blobs of at most 1 MiB.
- `verify`, `repair rederive` and `repair drop` reach the keys only a live
  segment holds; `repair drop --kind blob-trigrams-v2` (or
  `tree-trigrams-v2`) clears both of its columns, keyframes with patches.

## Backup directory (new, ADR 0026; no change to stored objects)
Written and read by `leep-server backup`, `restore` and `backup-verify`.
Nothing persisted by the server or sent over `/v1` changes.

```
<dir>/blobs/<2 hex>/<62 hex>              blob pool: the filesystem layout above (or any blob store via --blobs-to)
<dir>/blobs/packs/...                     packs copied whole from a packed source (ADR 0039): the "Packs" layout above
<dir>/snapshots/<name>/meta.db            metadata snapshot
<dir>/snapshots/<name>/manifest.json      written last, atomically; a snapshot without one does not exist
<dir>/snapshots/<name>/verified.json      the last `backup-verify` that passed, if any
```
`name` is the UTC time the run started, `YYYYMMDDTHHMMSSZ` (or `--name`).

The pool holds the source's packs as files when both sides keep packs
(ADR 0039): `packs/<id>.pack`, `packs/<id>.idx` and the tombstones of those
packs. In a bucket (`--blobs-to s3://...`) they use the object store layout
of ADR 0040, with tombstones at `packs/tombstones/<id>/<hash>`. Loose objects
stay loose. A pool may hold an object both loose and packed, and pools
written before ADR 0039 hold no packs; both read and restore the same way.

`meta.db` is a SQLite database with the schema of `schema_migrations` (ADR
0023) at the version in the manifest, whatever backend the metadata came from:
tables `changesets`, `changeset_dicts` (from schema 3), `store_features`
(from schema 4), `refs`, `derived`,
`ref_log` hold the rows of one read transaction, byte for byte, including
every `derived` kind (signatures, reviews and GC rows too) and compressed
changeset rows with the dictionaries they need. It is a single file (journal mode `DELETE`, no `-wal`).
The highest ref log `seq` ever issued is preserved (`sqlite_sequence`), so a
restore continues the numbering. It is never opened in place by a reader: tools
work on a scratch copy.

`manifest.json` (UTF-8 JSON; unknown fields are ignored and readers refuse a
`format` above the one they know):

| Field | Meaning |
|---|---|
| `format` | `1` |
| `leep_version`, `name`, `created_at` | writer version, directory name, unix seconds when sealed |
| `snapshot_taken_at` | unix seconds of the metadata read transaction: the recovery point |
| `source_backend` | `sqlite` or `postgres` |
| `schema_version` | newest migration applied to `meta.db`; a reader older than this refuses |
| `meta_file`, `meta_blake3`, `meta_bytes` | the file, its BLAKE3 (hex) and size; checked before any read |
| `counts` | `changesets`, `refs`, `derived`, `ref_log` row counts; a restore must load exactly these |
| `ref_log_last_seq` | highest ref log `seq` ever issued |
| `refs` | ref name to changeset id (hex) at the snapshot |
| `blobs` | `included`, `location`, `listed`, `already_present`, `copied`, `bytes_copied`, `replaced`, `vanished`, `only_in_backup`, `corrupt` (hashes the source held with wrong bytes); since ADR 0039 also `packs_listed`, `packs_already_present`, `packs_copied`, `pack_bytes_copied`, `packs_pruned`, `tombstones_copied`, `corrupt_packs` (0 or empty when absent; `tombstones_copied` is 0 since issue #155, as a backup no longer copies the source's tombstones into the pool) |
| `check` | `mode` (`closure`, `closure+rehash`, `skipped`), `ok`, `changesets`, `tree_nodes`, `blobs_checked`, `blobs_rehashed`, `problems`, `first_problems` |
| `elapsed_secs` | wall time of the run |

`verified.json` (UTF-8 JSON, written atomically; readers ignore unknown fields
and treat a file they cannot read, or with another `format`, as absent):

| Field | Meaning |
|---|---|
| `format` | `1` |
| `leep_version`, `verified_at` | writer version, unix seconds when the check passed |
| `meta_blake3` | the manifest's, at the time; a record for another file is ignored |
| `blobs_location` | the blobs checked: `pool` for the backup's own `blobs/`, else the `--blobs-from` URL without trailing slashes |
| `rehash` | whether the blobs' bytes were hashed too |

`backup-verify` deletes it before it checks, and writes it again only after a
pass. Binaries from before it ignore it. The sealed manifest is never rewritten.

`restore` accepts a snapshot when its `meta.db` matches `meta_blake3` and
`check.ok` is true, or a `verified.json` names that `meta_blake3` and the blobs
being restored from, or it is given `--accept-failed-check`. Both `check` and
`verified.json` say what the blobs held when they were written. `restore` does
not look for missing blobs before it loads the metadata; it hashes every blob it
copies, and its check of the restored stores then finds a missing one. So it
refuses `--no-check` when only `verified.json` vouches for the snapshot. Adding a manifest field is additive; changing the meaning of
an existing one needs a new `format`.

## Page cursors (additive API fields, no persisted change)

`LogResponse`, `SearchResponse`, `RefLogResponse`, `FilesResponse` and
`DiffResponse` gain an optional `next` (`#[serde(default)]`, omitted when
absent), and `GET /v1/log/{id}`, `GET /v1/search/{rev}`,
`GET /v1/reflog[/{name}]`, `GET /v1/files/{id}` and `GET /v1/diff` accept
`after=<cursor>`.
A response carries `next` when the page stopped before the end; the same
request plus `after=<next>` returns the following page, and concatenated pages
equal one uncapped answer. Requests without `after` answer exactly as before
apart from the extra field, so old clients are unaffected; old servers never
send `next`, so new clients stop after one page.

The cursor is opaque text, at most 4096 characters of base64url without
padding (`leep_derive::MAX_CURSOR_CHARS`). Clients must not parse or build
one. Today's layout (version 1) is `version (1 byte) | endpoint kind (1: log,
2: search, 3: ref log, 4: files, 5: diff) | fingerprint (16 bytes: the first bytes of BLAKE3 over
the kind and the postcard encoding of every query parameter that changes the
answer, but not `limit`) | postcard body`:

- log: either the walk's queue when the page ended (`Frontier`: up to 64
  changeset ids, each with the followed file's name for `follow=true` and the
  merge-side bound of the `log-filter-v1` walk, plus whether that walk had
  switched to the index) or, when the queue is wider, `Below { generation, id
  }` of the last entry, which restarts from the tip and skips what ranks at or
  above it. Every log walk pops changesets in descending `(generation, id)` and
  queues only ancestors of what it popped, so a walk seeded with the queue
  yields exactly the rest of the original walk. A page answered at an older
  changeset under `Leep-Indexing: stale-ok` wraps either in `Pinned { at,
  inner }` (ADR 0058), so later pages continue the walk of `at`; servers
  without it refuse such a cursor as malformed.
- search: the changeset searched (pinned, so later pages read the same tree
  even if `rev` moved) and the position after the last match kept (`path`,
  `line`), or after the last file finished (`line = u64::MAX`) when the scan
  budget cut the page short.
- ref log: the `seq` bound (`before`) of the next page.
- files and diff: the last path of the page (a postcard string); the next
  page holds the paths after it in byte order. The fingerprint covers the
  changeset id and the prefix with its `/`s trimmed (files), or `from`, `to`,
  the trimmed prefix and the rename threshold when `renames=true`, else none
  (diff). A path too long to fit a cursor cannot be paged past: that page is
  400 with code `cursor_unrepresentable` (`CURSOR_UNREPRESENTABLE_MARKER`
  ends its `error`), and the client repeats the request without `limit`.

`GET /v1/files/{id}` and `GET /v1/diff` (added later than the others) page
only when the request has `limit`; without it they answer the whole list in
one response, exactly as before, so a client that predates paging is never
cut short. `limit` above 10,000 (`leep_core::api::MAX_PATHS_LIMIT`) is
lowered to it, and 0 or a non-number is 400 `invalid`. `files` and diff
`entries` are sorted by path (byte order), as they always were. With
`renames=true`, renames are detected over the whole diff on every page and
each one is on the page that holds its `to` entry, so concatenated pages
(entries, renames, and `renames_truncated`, which every page repeats) equal
the unpaged answer.
Each such page therefore costs a full walk and rename detection of the
whole diff, so paging a renames diff of N pages costs about N unpaged
requests; the CLI and MCP server ask for renames diffs without `limit`, and
paging them is for UIs that want the first page early.

The server treats a cursor as untrusted: it checks the length before
decoding, then the version, kind and fingerprint, decodes the body strictly
(no trailing bytes), and checks that named changesets exist and that a log
queue is no wider than 64 entries and matches the query's walk (names only
with `follow`, bounds only from the indexed walk). Any failure is 400 with an
`error` that mentions the cursor; the client restarts without `after`. A
change to the layout bumps the version byte, so cursors from an older server
are refused rather than misread. `before` and `after` together on the ref log
are 400.

## Log summary entries (additive API parameter, no persisted change)

`GET /v1/log/{id}` accepts `fields=full` (the default, unchanged byte for
byte) or `fields=summary`; any other value is 400. A summary answers
`LogSummaryResponse`, `LogResponse` with each entry a `LogSummaryEntry`:
`{"id", "parents", "author", "timestamp", "message_first_line", "agent",
"files_changed", "generation", "root_tree"}` plus `path_at` and `renamed`
when a full entry would have them. `message_first_line` and `agent` (only the
`agent.*` keys of `extra`) are as in blame's `ChangesetSummary`;
`files_changed` is the number of paths in `changes`. `next`, `answered_at` and `behind`
are as in `LogResponse`, and a cursor from either shape continues the other
(`fields` is not part of the cursor fingerprint). Servers that predate the
parameter ignore it and send full entries, which clients project.

## Request limits (additive, ADR 0020)

Nothing persisted changed. On the wire, any endpoint may now answer `429` with
a `Retry-After` header (whole seconds) and the usual `{"error": ...}` body when
a token is over its rate or concurrency limit, and `413` with the same JSON
body when a request body exceeds a token's `max_body` (the global limit's 413
is unchanged). Clients should treat 429 as retryable after the delay for reads.
The tokens file gains optional entry fields `rate` (requests per second,
fractions allowed), `burst`, `concurrency` and `max_body` (bytes). Each is a
number, except `rate`, `concurrency` and `max_body` also accept `"unlimited"`
to override a server-wide default; `burst` is a whole number of at least 1 and
needs a rate. A file without them parses as before, and unknown fields are
still refused. New flags and variables: `--rate-limit`/`LEEP_RATE_LIMIT`,
`--rate-burst`/`LEEP_RATE_BURST`,
`--max-concurrent-per-token`/`LEEP_MAX_CONCURRENT_PER_TOKEN`,
`--read-max-body-bytes`/`LEEP_READ_MAX_BODY_BYTES`. A later optional field
of entries with `"spawn": true` is `agents_limit_factor` (a whole number of at
least 1, or `"unlimited"`), with the flag
`--agents-limit-factor`/`LEEP_AGENTS_LIMIT_FACTOR`.

## Read class refusals (additive header, ADR 0060)

Nothing persisted changed, and no field, code or route was added. A server
may refuse `GET /v1/search/{rev}` when the search class is at its
concurrency limit (`--read-concurrency`): `503`, code `unavailable`, the
usual `ErrorResponse` body, `Retry-After` (whole seconds, 1 to 10), and the
new response header `Leep-Refused: <reason>`.

- `Leep-Refused` means a Leep server refused the request before doing any
  work, so it may be sent again unchanged, even a request that is not
  idempotent. Only a Leep server sets it, and only on such a refusal; a
  `503` without it, which a proxy or balancer may also send, promises
  nothing. Since 2026-12-28 it is also on one `429`, that of a token past
  its share of the body budget (a quarter of it, or the largest body the
  server takes if that is more); other `429`s are rate and concurrency limits
  and never have it.
- Values: `read-class` (an expensive read whose class is full),
  `admission` (a land refused because its ref's queue is full, see
  [Land admission](#land-admission-additive-header-value-adr-0060)) and
  `body-budget` (the in-flight body budget's `503`, `--max-inflight-bytes`,
  and the `429` of a token past its share of it)
  and `note-lock` (a note write or report that waited 2 s for another of
  the same principal, or for the note's row held by another write, ADR
  0098) and `events` (a waiting `GET /v1/events`
  past its waiter caps, ADR 0099) and `events-lock` (a `GET /v1/events`
  whose read of the events' bounds waited 2 s for the store's events lock,
  ADR 0099).
  Clients should treat any value as "refused before any work" and must
  not depend on the list being closed.
- A follower that relays a forwarded land's answer (ADR 0056) copies
  `Leep-Refused` along with `Content-Type` and `Retry-After`, unless an
  earlier forward of the same land got no answer: that one may have landed,
  so the refusal comes without the header (ADR 0060, amendment of
  2026-12-27).
- `leep` retries a `GET` answered this way like a `429`: at most four tries,
  waiting `Retry-After` plus up to 50% jitter, and reporting a wait over
  10 s instead of sleeping. Refused with `body-budget`, a request to any
  route is sent again until its next wait would pass 300 s in all, as a
  refused land is; not an event read, a read with a short limit of its own, or
  one that only adds a hint. Older clients report the `503` as a server
  error, whose message says to retry, and ignore the header on a
  `429`.

## Rebase onto (new endpoint, ADR 0062)

`POST /v1/refs/{name}/rebase-onto` is new. Body `RebaseOntoRequest`:
`onto` and `expected_base` (changeset ids) and the optional `land_id`
(as `LandRequest`'s, omitted when unset). Answer `RebaseOntoResponse`,
tagged by `status`: `{"status": "moved", "head": id, "rebased": [[original,
copy], ...]}` (`rebased` empty for a fast-forward or a no-op, and defaulted
when absent), or `{"status": "conflicts", "onto", "conflicts", "clean"}`
with the fields of `LandResponse::Conflicts`, its `clean` blobs stored the
same way. A merge base other than `expected_base` is 409 `cas_lost` with
`retry: false`; a
`--protect-ref` ref is 422 `not_forward` (400 before ADR 0085); a land id recorded for another
`onto` is 400 `land_id_reused`. The move is a ref log entry with operation
`git-mirror`, and a keyed one records `land_id` with `onto` as its
`land_changeset`, so rebase-onto and lands share a ref's land ids.

`POST /v1/refs/{name}` and this endpoint share the route, since ref names
hold `/`: a `POST` whose path ends in `/rebase-onto` is always this
endpoint, so a ref whose name ends in `/rebase-onto` can no longer be moved
by `POST /v1/refs/{name}` (`land` still moves it). No other shape, stored
object or table changed.

## Land admission (additive header value, ADR 0060)

Nothing persisted changed, and no field, code or route was added. A server
with `--land-queue-batches N` (default 4 since E5c; it was `off`) refuses
`POST /v1/land` when the land would wait behind more than `N` batches of
its ref's queue, its own included: `503`, code `unavailable`, the usual
`ErrorResponse` body, `Retry-After` (whole seconds, 1 to 10) and
`Leep-Refused: admission`.

- The refusal comes before the changeset is read and before anything is
  queued or recorded, so the land id stays free and the land may be sent
  again, with or without a land id. A keyed land whose id the ref already
  recorded is answered from the record (`200`, or `400`
  `land_id_reused`) instead of being refused.
- Only the server that batches the ref's lands refuses: the land lease
  holder under `--land-coordination on`. A follower relays the leader's
  `503` with its `Retry-After` and `Leep-Refused`. After a forward that got
  no answer, a refusal keeps `Retry-After`, has no `Leep-Refused`, and says
  that the land may have landed.
- `leep land` sends the land again after `Retry-After` (at least 100 ms, so
  a `Retry-After: 0` does not resend at once) plus up to 50% jitter, under
  the same land id, until it has waited 300 s in all (60 s before ADR 0156).
  The MCP server returns a retryable tool error with `retry_after` instead
  of waiting. Older clients report the `503` as a server error; they resend
  a keyed land after it as after any `5xx`, and never resend an unkeyed one.
- The body budget's `503` now carries `Leep-Refused: body-budget` too.

## Error codes (additive API field, no persisted change)

`ErrorResponse` gains `code`, and `AmbiguousPrefixResponse` too: a string
omitted when unset and absent from older servers. Every error body a server
of this version sends carries one, including the answers that used to be
plain text or empty (the global body cap's `413`, the request timeout's
`408`, an unknown route's `404`, a `405`), which are now `ErrorResponse`
JSON with the same status; other answers keep their `error` text. An
unknown route's `error` reads `no such endpoint: METHOD /path; the server
may be older than the client`, from an explicit fallback route, so a client
can tell leep-server's 404 from an empty one sent by a proxy or edge in
front of it. The codes are a stable
contract: a code keeps its meaning forever, new ones may be added, and a
client treats an unknown or absent code by its HTTP status.

| Status | `code` | Condition |
|---|---|---|
| 422 | `needs_review` | a land or ref move onto a ref whose review policy some changeset does not meet (400 before ADR 0085) |
| 422 | `not_signed` | a land or ref move onto a ref that needs every changeset signed by a trusted key (400 before ADR 0085) |
| 422 | `not_forward` | a move of a land-policy-protected ref, or of a protected ref (`--protect-ref`), that is not a fast-forward (400 before ADR 0085) |
| 400 | `tag_immutable` | a move of a tag, or a land onto one |
| 400 | `land_id_reused` | a land id the ref already recorded for another changeset (ADR 0057); `land` carries the record |
| 400 | `invalid_name` | a ref name the validator refuses |
| 400 | `ambiguous_prefix` | a short id matching several changesets (`AmbiguousPrefixResponse`) |
| 400 | `cursor_unrepresentable` | a paged `GET /v1/files` or `/v1/diff` whose page would end at a path too long for a cursor (added with file and diff paging): repeat the request without `limit` |
| 400 | `too_many_review_requests` | a review request from a principal that already has 100 open ones (ADR 0086) |
| 400 | `too_many_sessions` | a session declared by a principal that already has 1000 active ones (ADR 0095) |
| 400 | `too_many_notes` | a note from a principal that already has 200 open ones (ADR 0098); past 30 notes in an hour the answer is 429 `rate_limited` |
| 400 | `invalid` | any other bad request (also `405`) |
| 401 | `unauthorized` | no token, or an unknown one |
| 401 | `token_expired` | a known token past its `expires` (ADR 0007): fetch a new one; retrying will not help |
| 403 | `review_lineage` | an approve or reject (or a review request naming a reviewer) from the changeset creator's own lineage: itself, an ancestor or a descendant, or a sibling when the policy says so; the message names the rule (ADR 0112) |
| 403 | `forbidden` | a `read` token on a write, a `"review": false` token posting a review, or a session or note changed by a principal not its own |
| 404 | `ref_missing` | a land onto a missing ref with `create: false` (ADR 0036) |
| 404 | `not_found` | anything else that does not exist |
| 408 | `timeout` | the request timeout ran out; the request may or may not have applied |
| 409 | `cas_lost` | a concurrent update won repeatedly (a land that kept losing, `retry: true`): read again and retry; or the request was made against a state that has changed (`retry: false`): sending it again does not help until something else changes, so read the new state first |
| 409 | `forward_failed` | the land could not reach the server coordinating its ref (`retry: true`); nothing landed here, retry (ADR 0056) |
| 410 | `cursor_expired` | an events cursor older than the events kept, or from another store (ADR 0099): resync and read on from `oldest` |
| 413 | `too_large` | the body is over the server's or the token's limit (`--max-body-bytes`, `--max-blob-bytes`, `--max-json-body-bytes`, `max_body`) |
| 429 | `rate_limited` | a rate or concurrency limit, or a token over its share of the body budget; see `Retry-After` |
| 500 | `internal` | the server failed |
| 503 | `indexing` | the index is too far behind; see `indexing` and `Retry-After` (ADR 0058) |
| 503 | `not_leader` | the server no longer coordinates lands on that ref; send the land again (ADR 0056) |
| 503 | `unavailable` | overloaded or busy, including request bodies in flight at the server's limit (`--max-inflight-bytes`), an expensive read whose class is full (`--read-concurrency`, ADR 0060) and a land whose ref's queue is full (`--land-queue-batches`, ADR 0060), with `Retry-After` when known: back off and retry. With `Leep-Refused` the request was refused before any work and may be sent again, an unkeyed land included; without it nothing is promised |

A lost `POST /v1/refs/{name}` swap is unchanged: `409` with `CasRefResponse`
(`ok: false`), not an error body. The marker texts (`NEEDS_REVIEW_MARKER`,
`NOT_SIGNED_MARKER`, `NOT_FORWARD_MARKER`, `MISSING_REF_MARKER`) stay in the
messages, so clients that match them keep working; the CLI and the MCP server
go by `code` when it is present and by the markers otherwise. The constants
are `leep_core::api::error_code`.

**Policy refusals are 422 (ADR 0085).** The three policy codes above were
answered with `400` and an error text starting `invalid input: `; they are
now `422 Unprocessable Entity` with the same `code`, the same marker in the
text and no `invalid input: ` prefix. Clients that go by `code` or the
markers are unaffected; ADR 0034 clients map any 4xx other than 401, 403,
404, 408, 409, 413 and 429 to a user error (exit 1), so older CLIs, the MCP
server and the git mirror treat the `422` exactly as the `400`. Nothing
persisted changed.

`PathReview` (`GET .../review-status`) later gained `carried_from`: the
changeset whose reviewers' verdicts counted on that path because the
judged changeset makes exactly the change it made there (ADR 0085). Omitted
when unset; older servers never send it and older clients ignore it.

`ErrorResponse` later gained `land` (`LandRefusal`), set only on a 400
`land_id_reused` and omitted otherwise: `{"land_id": "<hex>", "changeset":
"<id>", "landed": "<id>"}`, the land id, the changeset the ref recorded for
it, and the changeset the ref moved to for that land (omitted when unknown).
Clients read it instead of parsing `error`, whose text is unchanged; older
servers never send it, and older clients ignore it. Nothing persisted
changed.

`ErrorResponse` later gained `retry` (bool), set on a 409 error body
(`cas_lost`, and `forward_failed`, which is always `true`) and omitted
otherwise. `true`: a concurrent update won or a forward failed, and the
same request may succeed if sent again. `false`: the request was made
against a state that has changed (a note no longer open or stale, a
rebase's `expected_base` that moved, a git style already chosen, an agent
name used before), so sending it again does not help until something else
changes, and a client reads the new state first. Text and code are
unchanged (`cas_lost` either way). An older
server leaves `retry` out, and that absence says neither: a client goes by
status as before. A lost `POST /v1/refs/{name}` swap is still a
`CasRefResponse`, not an error body. Nothing persisted changed.

## Request ids (additive header and API field, no persisted change)

Every request may carry `X-Request-Id`. The server keeps it when it is 1 to
128 characters of `A-Z a-z 0-9 . _ : / -`, else it replaces it with 32 random lowercase hex digits; a request without one gets a
random one too. Every response carries the id it used in `X-Request-Id`, and
every JSON error body (`ErrorResponse`, `AmbiguousPrefixResponse`) gains
`request_id`, omitted by older servers. The server logs each request under it
(OPERATIONS.md, "Logs") and passes it on when it forwards a land to the
server coordinating the ref. Success bodies are unchanged. Clients that send
nothing see only the new header and field.

## Bisect state (new client file, no server change)

`leep bisect` keeps its state in a new file, `.leep/bisect.json`, present
only while a bisect is in progress and removed by `leep bisect reset`. It is
not an API and is never sent to the server; `.leep/state.json` is unchanged,
so an older CLI ignores the bisect (and does not refuse `commit` during one).
It is a JSON object:

| Key | Type | Meaning |
|---|---|---|
| `original_base` | changeset id | The base when the bisect started; `reset` checks it out again. |
| `original_ref` | string | The target ref when the bisect started; `reset` restores it. |
| `bad` | changeset id, optional | The bad changeset; absent until one is marked. |
| `good` | array of changeset ids | Good changesets, in marking order. |
| `skip` | array of changeset ids | Skipped changesets. |
| `log` | array of `{op, id, subject}` | Every mark, oldest first, for `bisect log`: `op` is `bad`, `good`, `skip` or `first_bad` (the answer, logged once found), `subject` the first line of the changeset's message. |

Every key but `original_base` and `original_ref` may be absent and defaults
to empty, so later CLIs can add keys the same way.

## Private checkout mark (new client file, no server change)

`leep private on` writes `.leep/private.json`; `leep private off` removes
it. While anything is at that path (in this checkout's `.leep` or in any
directory above it), `leep` and the programs on its client refuse to send a
request that writes (CLI.md, "A private checkout"). It is not an API and
is never sent to the server; an older CLI ignores it. It is a JSON object:

| Key | Type | Meaning |
|---|---|---|
| `since` | integer | Unix seconds when it was set. |
| `note` | string, optional | Why, in the setter's words; shown by `leep status`. |

A file that does not parse, a link to nothing, or a `.leep` that cannot be
searched still counts as set.

## Author settings (optional client config field, no server change)

The CLI's `.leep/config.json` (the working copy's settings: `server`,
`target_ref`, `prefixes`, `token`) gains the optional `author`, a string
written by `leep config author`. It is omitted when unset
(`skip_serializing_if`), so a config without one is written exactly as
before, a file written before it existed loads unchanged (`serde(default)`),
and an older CLI ignores the key. An older CLI that rewrites the file (for
example `leep switch` saving `target_ref`) drops it, as it would any key it
does not know.

The working copy's `.leep/config.json` may also hold `commit`, an object
whose only key so far is `trailers`, a list of strings (`"Key: value"` or
`"Key=value"`) that `leep commit` appends to every message before any
`--trailer`. It is written by hand, omitted when empty, and loads as empty
when absent; an older CLI ignores it (and drops it on a rewrite, as
above).

`leep config --global` writes a new per-user file, `config.json` under
`$XDG_CONFIG_HOME/leep/` (else `%APPDATA%\leep\` on Windows, else
`~/.config/leep/`): a JSON object whose only key so far is `author`. The CLI
keeps keys it does not know when it rewrites that file. Neither file is sent
to the server; the author ends up in `Changeset.author` as before, and no
changeset, tree, hash or API shape changed.

## Sparse profiles (repository file and optional client config fields, no server change)

`.leepprofiles` is an ordinary tracked file at the root of a repository; the
server gives it no meaning. Its syntax is a line format: `[NAME]` starts a
group, `@NAME` takes in another group, `#` after a space or at the start of
a line starts a comment, and any other line is a path as `--prefix` takes
it (docs/CLI.md, "Sparse profiles"). An older leep ignores it.

The CLI's `.leep/config.json` gains the optional `profile` (a group name)
and `extra` (a list of paths added beside it). Both are omitted when unset,
load as unset when absent, and an older CLI ignores them, and drops them
on a rewrite, as for `author` above; `prefixes` still holds the whole list,
so an older CLI keeps the copy's paths and only stops following the
profile. No changeset, tree, hash or API shape changed.

## Resolving a conflicted land (optional client state field, no server change)

When `leep land` answers conflicts and rebases the working copy onto the
ref's head, `.leep/state.json` gains the optional `resolving`:

| Key | Type | Meaning |
|---|---|---|
| `from` | array of changeset ids | What the land tried to add, newest first: the first-parent chain from the landed changeset down to the generation of its merge base with the head, at most 64. |
| `target_ref` | string | The ref the land was onto. |
| `onto` | changeset id | The head the conflicts were against, which became the base. |
| `message` | string, optional | The replaced changeset's message when `from` holds exactly one: the default message of the resolution commit. Absent for a stack and in files written before it existed. |

The next `leep commit` whose base is still `onto` (not a merge or a
cherry-pick) records `extra["leep.rebased_from"]` = the `from` ids joined
with commas, the same key a cherry-pick sets to one id; without `-m` it
takes `message` as its message, when present. A land that lands
and any checkout (`checkout`, `sync`, `switch`, `reset --hard`) remove the
field. It is omitted when absent (`skip_serializing_if`), a state file
without it loads unchanged (`serde(default)`), and an older CLI ignores it.
The extra is a forgeable hint: a server that carries review verdicts across
the rebase compares content and never trusts the ids alone. No changeset,
tree, hash or API shape changed.

## Restack journal (optional client state field, no server change)

While `leep restack` is stopped on a conflict, or between its last copy and
the end of its run, `.leep/state.json` gains the optional `restack`:

| Key | Type | Meaning |
|---|---|---|
| `branch` | string | The stacked branch, and the working copy's target before the restack. |
| `branch_tip` | changeset id | Its tip when the restack began; `--abort` goes back to it. |
| `target` | string | What the copies go onto, as typed (`--onto`, default `main`). |
| `target_head` | changeset id | Its head then: the first copy's parent. |
| `name` | string | The ref the restack makes. |
| `left` | array of changeset ids | Commits still to copy, oldest first; while stopped, the first is the one whose conflict is being resolved. |
| `copied` | array of [original, copy] pairs | Copies made so far, oldest first. |
| `onto` | changeset id | Where the copies so far end. |
| `notes` | array of strings, optional | What was left out, printed at the end. |
| `publish` | changeset id, optional | Set once every copy is made: where `name` is created. |
| `taken` | object, optional | What the run took as already on the target: `held` (changeset id), `count`, `how` (string), `confirmed`, `forced` (booleans), and `ids` (changeset ids, newest first, only when not confirmed or forced). For the JSON output. |
| `stop_paths` | object, optional | The paths the current stop writes, each with the content it writes there (a blob hash, or null where it removes the path), saved before its first write. A path is the stop's to throw away once the stop was written in full (`pick_in_progress`) or while it holds that content; with the conflicting commit's paths, these are the only ones `--continue` commits. |
| `stop_kinds` | object, optional | The kind each file in `stop_paths` is written with (`regular`, `executable`, `symlink`); a path missing from it (a journal from before it) is told by its content alone. |
| `took_ignored` | array of strings, optional | Paths an ignore rule matches that the resolution `--continue` committed took in; for its JSON output (`ignored_paths`). |
| `resolved` | array of changeset ids, optional | Commits made while stopped (resolutions and commits by hand) that the copies hold, oldest first; `--abort` names them. |
| `aborting` | object, optional | Set by `--abort` in one save before its first write, with what it found: `kept` and `kept_tip` (the commits made while stopped), `discarded` (paths), `branch_head` and `made`. While set, `--continue`, `commit` and `status` refuse and `--abort` runs again to the end. |

While it is set, commands that move the base, land, or start a merge or
pick refuse. While stopped, the working copy's target in
`.leep/config.json` is `restack:NAME`, not a valid ref name, so a leep
from before the field, which drops it when it rewrites the file, cannot
land or sync from there. Nothing is sent to the server.

## Squash mark (optional client state field, no server change)

`.leep/state.json` gains the optional `squashed_from`: the branch whose
`leep land --squash` moved the working copy to its target, set by that
squash and cleared by a switch that succeeds or a land that names the
target (not by `leep bisect reset`, which puts the copy back on that
target). While it is set, a plain
`leep land` refuses. Absent means none; an older leep ignores it, and one
that rewrites the file drops it, which only lifts the refusal. Nothing is
sent to the server.

## Restack origin (optional client state field, no server change)

`.leep/state.json` gains the optional `restacked_from`: `{branch, from,
tip}`, the ref the last `leep restack` made, the ref it copied the
commits of, and `from`'s tip then, set when the new ref is made. While the
working copy's target is `branch` and the server says `from` is still at
`tip`, a `review_ref` notice about `from` is left out of what is shown (a
held one stays held). `tip` is optional; without it nothing is left out.
`leep branch -d`/`-D` of either ref, and `leep branch` or `leep switch -c`
making a branch of either name, clear the field. Absent means none; an
older leep ignores it, and one that rewrites the file drops it, which only
lets that notice through again. Nothing is sent to the server.

## Open sparse operations (optional client state fields, no server change)

`.leep/state.json`'s `overlaying` gains the optional `sparse`, written by a
merge, cherry-pick, revert or land resolution in a sparse working copy that
stops on a conflict while the other side changes paths outside the prefixes
([ADR 0145](adr/0145-sparse-merges-carry-changes-outside.md)):
`{prefixes: [...], outside: {path: "M" | "D"}}`, the prefixes when the
operation started and its clean changes outside them. `overlaying` is then
`{base, paths, sparse}` with `paths` the paths the operation wrote. It is
saved only after the last file is written, so a state cut off while
writing has no `sparse` and reads as a cut-off. The list is for display
only: the commit asks the server again.

`overlaying` was chosen because every older leep reads it as a write cut
off, refuses every command except `--abort` and `checkout --force`, and so
never commits the operation without the changes outside. This leep reads
`overlaying` with `sparse` as the open operation, not a cut-off.

`pick_in_progress` gains the optional `temp`: the id of the inverse a
revert stored, so the commit asks the server with the same changeset.
Absent (an older leep, or a cherry-pick), the commit uses `from`, and for
a revert makes an equal inverse again.

## Finishing a cut-off sync or land (optional client state field, no server change)

`.leep/state.json`'s `overlaying` gains the optional `resume`, written by a
`sync` or `land` that carries uncommitted changes onto a new base, in the
same save as `paths`, before its first write: `{by, to, snapshot, labels}`,
the command (`sync` or `land`), the new base, the changeset the
uncommitted changes were stored as, and the ref the conflict markers name.
Running `sync` or `land` again asks the server for the plan from `snapshot`
onto `to` again and writes only the listed `paths`; `sync --abort` writes
`snapshot`'s files over them on the old base. Each listed path must hold
`snapshot`'s file or the plan's (or be absent where that one is); any
other content is kept with `leep saved` before it is written. A run that
finishes a cut-off one keeps that one's `paths` with its own on record
until it is done.

Absent (a state an older leep wrote) means the write cannot be finished:
the refusal and `checkout --force` are as before. An older leep ignores
the field, so it reads such a state as any cut-off write and refuses as
before; one that rewrites the file drops `resume`, which only takes away
the rerun.

## Ignore files outside a sparse copy (new client file, no server change)

In a sparse working copy, `leep status` and `leep commit` read the root
`.gitignore` and `.leepignore` that lie outside the prefixes, and so are not
on disk, from the server at the base, and keep them in
`.leep/outside-ignore.json`, so later runs make no request until the base
changes (a commit on that base, which cannot change them, carries them
over). It is a cache: not an API, never sent to the server, ignored by an
older CLI. A file that is missing, does not parse or names another base is
read as absent; it is written atomically, and a failed write is ignored.
It is a JSON object:

| Key | Type | Meaning |
|---|---|---|
| `base` | changeset id | The base the files were read at. |
| `files` | object | Each ignore file's name to its text, or `null` when the server said the base has none. A failed read is not kept. |

## Review overlap notices (new notice level, field and sub-path, ADR 0140)

A landed `POST /v1/land` answer on a `review/` ref may carry notices of the
new level `review_ref` in its existing `notices`. Each names another open
review ref in `untrusted.title`, who last moved it in `principal`, the
first shared path in `untrusted.path`, up to five shared paths in the
new optional `NoticeText.paths` (`#[serde(default)]`, left out when
empty), and in `count` how many files the two refs share, of which `paths`
names the first five (only each ref's first 2,000 changed paths, in path
order, are compared, so files shared past those are not counted) (servers before it was set leave it
out, so a client says "at least 5" when exactly five came; `count` keeps
its meaning, a crowd's size, for the other levels). `Notice.level` was already an open string, and clients print a
level they do not know as it is. `GET /v1/refs/{name}/overlaps` is a
sub-path of the existing ref route (like `/checks`) and answers JSON
`ReviewOverlapsResponse { head?, notices, pending }`; `pending` can stay
true while the server is busy or the default ref does not exist, so a
client limits how long it asks. An older server
answers it as a ref of that full name that does not exist (`RefResponse`
with `target: null`), so a client asks only servers that list
`review-overlaps` in `features` (`GET /v1/ready` and the features
header). Nothing is stored (the paths are kept in memory only), and no
existing endpoint or field changed.

`GET /v1/review-refs?path=P[&limit=N]` (ADR 0140, amendment of 2026-12-26)
is new and answers `ReviewRefsResponse { refs, pending, cut, more }`, each
ref a `ReviewRefEntry { name, head, actor?, moved_at, paths, count,
uncompared?, cut? }` (`uncompared` left out when 0, `cut` when false);
every field but `name`, `head` and `moved_at` may be left out. Servers that
answer it list `review-refs` in `features`, last; an older server answers
404 without Leep's route header. The CLI adds `review_refs` beside the
sessions in `leep --json who PATH` only when the server answered. Nothing
is stored, and no existing endpoint or field changed.

## Line log (new endpoint, ADR 0144)

`GET /v1/log/{id}/lines?path=P&start=S&end=E[&limit=N][&after=CURSOR]` is
new and answers `LineLogResponse { entries, stops?, next? }`, each entry a
`LineLogEntry { changeset, path, from?, created?, text_omitted?, ranges }`
and each range a `LineRange { old_start, old_lines, new_start, new_lines,
old, new }`; `LineLogStop.reason` is an open string (`not_text`,
`too_large`, `walk_limit`, `too_many_lines`, `too_many_parents` today)
that clients print as it is when they do not know it. Its cursor is a new
kind in the existing cursor layout, so a cursor of another endpoint is
refused. Servers that answer it list
`line-log` in `features` (`GET /v1/ready` and the features header); an older
server answers 404 without Leep's route header. Nothing is stored, and no
existing endpoint or field changed.

## Saved copies (new client files, no server change, ADR 0146)

`.leep/saved/<N>/` holds one kept entry, `N` a decimal number never reused
(the highest given is in `.leep/saved/last`, written through a temporary
file and a rename; a value past 999,999,999,999 is ignored). It is written as
`.leep/saved/tmp-<pid>-<n>/` and renamed into place after its files are
synced and its manifest written; a `tmp-*` folder left by a killed command
is removed by the next one. An entry is deleted (by `leep saved delete` or
by aging out) by renaming it to a `tmp-*` name first, then removing that,
so an entry is whole or gone: what a failed removal leaves is a `tmp-*`
folder, never a copy, and the next one tries again. `files/0001`, `files/0002`, ... hold the bytes
(a link's target text for a link), in manifest order. `manifest.json`:

| Field | Type | Meaning |
|---|---|---|
| `version` | integer | `1`. A reader refuses a manifest of another version. |
| `time` | integer | Unix seconds when it was kept. |
| `command` | string | The command's name, never its arguments. |
| `base`, `target` | changeset id or null | The working copy's base, and what the command was moving to. |
| `folder` | string, optional | The folder the files were in when not this working copy (a removed workspace). |
| `files` | array | Each `{path, raw?, kind, mode?, size, hash, did}`: the repository path, the raw name as hex when it is not UTF-8, `regular`, `executable` or `symlink`, the Unix permission bits, the size, the blob hash of the bytes, and `overwrote` or `deleted`. |
| `not_kept` | array, default `[]` | Each `{path, size, why}`: a file the command discarded without a copy. |

Every `path` is checked like the paths in `state.json` (a plain relative
path, no `.` or `..`, no reserved name), and its first part may not be
`.leep` or `.git`; a copy whose bytes do not match `hash` is refused, and
an entry whose copies are missing or not of the `size` given is listed
as unreadable and never pruned. `mode` is written back as its `rwx` bits
only, the executable bits following `kind`.
Folders are created 0700 and files 0600 on Unix. Other names under
`saved/` (`<seconds>-<pid>/` folders of an older `apply` or rollback,
files named by path) are left as they are, except by `leep saved delete`.

## Conflicts that name where a deleted file went (optional API and client state fields)

`Conflict` in the `/v1` merge, rebase and land answers gains the optional
`renamed` and `rename_unsearched`
([ADR 0147](adr/0147-conflicts-name-where-a-deleted-file-went.md)). For a
conflict where one side deleted the path and the other changed it,
`renamed` is `{to, similarity, exact, also}`: the path the deleting side
moved the file to, as `GET /v1/diff?renames` pairs it on the diff from the
merge base to that side; `also` (left out when 0) counts other files that
side added with the same content and kind, `to` being the first in path
order. `rename_unsearched: true` (left out when false) says the search
failed, ran out of time or stopped at its limits, so no `renamed` does not
mean no rename. A server that has them lists `conflict-renames` in
`/v1/ready`'s features. `Conflict` is JSON only, never postcard.

Each entry of `.leep/state.json`'s `sides` gains the optional `deleted`
for such a conflict: `{kept: "ours" | "theirs", renamed?, unsearched?}`,
`kept` being the side whose version the operation left at the path (no
file when that side is the delete). `leep resolve PATH` without a side
reads it to refuse while the path still holds that. It is written from the
conflict's shape, so it is there with any server. An older leep ignores
it, and one that rewrites the file drops it, which lets a plain resolve
through as before.

`deleted` gains the optional `base` (`{content, kind, size}`, as a side's
`file`): the file both sides started from, which `leep resolve --into
TARGET PATH` merges with. A conflict recorded without it (by a leep
before this field) is refused by `--into`, which names the hand way; an
older leep ignores the field. Nothing changes on the server or in `/v1`
(ADR 0147).
