//! Every kind of derived row, and what verification and repair may do with it
//! (ADR 0025). The table here is the single source for `verify --derived`,
//! `repair rederive` and `repair drop`, and for the lists in the docs.

use leep_core::check::CHECK_KIND;
use leep_core::review::{
    DELEGATED_ANCESTORS_KIND, DELEGATED_REVIEWER_KIND, REVIEW_KIND, REVIEW_SOURCE_KIND,
};
use leep_core::review_index::{REVIEW_INDEX_COMPLETE_KIND, REVIEW_INDEX_KIND};
use leep_core::review_request::CREATED_BY_KIND;
use leep_core::signature::SIGNATURE_KIND;
use leep_core::squash_of::{
    SQUASH_HELD_COMPLETE_KIND, SQUASH_HELD_KIND, SQUASH_LOOKS_KIND, SQUASH_OF_KIND,
};
use leep_core::Error;

use crate::changeset_gc::{CS_CONDEMNED, CS_DOOM, CS_RESCUE, GC_FENCE_ACTIVE};
use crate::changeset_reach::CS_REACH;
use crate::derived::{
    DerivedKind, Generation, HistoryTree, LastMerge, LogFilterIndex, RootTree, Skiplist,
    HISTORY_NODE_KIND, LOG_FILTER_NAME_KIND,
};
use crate::gc::{BLOB_CLAIM, BLOB_CONDEMNED, BLOB_DOOM, BLOB_DOOM_SEEN, BLOB_RESCUE, GC_MARK};
use crate::gc_segments::GC_MARK_SEGMENTS;
use crate::git_map::{GIT_BLOB_KIND, GIT_COMMIT_KIND, GIT_OID_KIND, GIT_STYLE_KIND, GIT_TREE_KIND};
use crate::search::{
    BLOB_KEYFRAME_KIND as BLOB_KEYFRAMES, BLOB_KIND as BLOB_TRIGRAMS,
    KEYFRAME_KIND as TREE_KEYFRAMES, RETIRED_BLOB_KIND as RETIRED_BLOB_TRIGRAMS,
    RETIRED_TREE_KIND as RETIRED_TREE_TRIGRAMS, TREE_KIND as TREE_TRIGRAMS,
};
use crate::signatures::REBASED_ORIGIN_KIND;

/// Name of the blame cache kind, keyed by a hash of (changeset, path). The
/// `-v2` and later blames follow renames and merged branches (ADR 0065);
/// `-v2` rows could credit a merged branch's changesets with lines they never
/// had, so `-v3` starts afresh.
pub const BLAME_KIND: &str = "blame-v3";

/// Name of the kind holding history-index nodes.
pub const HISTORY_NODE: &str = HISTORY_NODE_KIND;

/// How rows of a kind are found and checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KindClass {
    /// One row per changeset, a pure function of the changeset and its
    /// parents' rows: recomputed in history order.
    PerChangeset,
    /// Keyed by the hash of the object the row describes: recomputed from
    /// that object.
    Content,
    /// Keyed by a hash of (changeset, path): checked for paths that can be
    /// named, never enumerated.
    PerPath,
    /// Attestations written by clients: checked for structure, not
    /// recomputed.
    Attestation,
    /// Garbage collection and rebase bookkeeping: checked for structure.
    Bookkeeping,
}

/// What `repair drop` does with a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropPolicy {
    /// Rows derive again from history on demand. `also`: kinds that go with
    /// it, in the same walk, because they only make sense together.
    /// `first`: kinds that vouch for its rows (a marker saying they are
    /// complete), deleted to the last row before any row they vouch for, so
    /// a drop cut short never leaves a marker over rows that are gone.
    Allowed {
        first: &'static [&'static str],
        also: &'static [&'static str],
    },
    /// Refused, for this reason.
    Refused(&'static str),
}

/// What `repair rederive` does with a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rederive {
    Yes,
    /// Not directly; the text says what to do instead.
    No(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct KindInfo {
    pub name: &'static str,
    pub class: KindClass,
    /// One line for `--help`-style listings and the docs.
    pub summary: &'static str,
    pub rederive: Rederive,
    pub drop: DropPolicy,
}

const GC_REFUSAL: &str = "garbage collection fence state (ADR 0012), not derived from history; \
    dropping it can let a collect delete a blob a client was just told it may reuse";

const GIT_REDERIVE: &str =
    "git ids are derived when asked for; `repair drop --kind git-commit-v1` \
    removes every git map row, and they are recomputed on demand";

const GIT_DROP: &str = "the git maps are dropped together, so a reverse row never outlives the \
    forward row it mirrors; drop git-commit-v1, which removes all four";

const CS_GC_REFUSAL: &str = "changeset garbage collection fence state (ADR 0059), not derived \
    from history; dropping it can let a collect delete a changeset a writer rescued";

/// All kinds, in the order a pass must check or rewrite them: a kind comes
/// after every kind its recomputation reads.
static KINDS: &[KindInfo] = &[
    KindInfo {
        name: Generation::NAME,
        class: KindClass::PerChangeset,
        summary: "1 + the largest parent generation",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: Skiplist::NAME,
        class: KindClass::PerChangeset,
        summary: "first-parent ancestors at power-of-two distances",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: LastMerge::NAME,
        class: KindClass::PerChangeset,
        summary: "generation of the nearest merge on the first-parent chain",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: RootTree::NAME,
        class: KindClass::PerChangeset,
        summary: "hash of the changeset's root tree (rewriting also restores tree nodes)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: HistoryTree::NAME,
        class: KindClass::PerChangeset,
        summary: "pack of path-history nodes naming the index's root (rewriting also \
                  restores the pack's other parts)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[HISTORY_NODE_KIND],
        },
    },
    KindInfo {
        name: LogFilterIndex::NAME,
        class: KindClass::PerChangeset,
        summary: "authors and agent values in stretches of history, for filtered logs \
                  (rewriting also restores author names)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[LOG_FILTER_NAME_KIND],
        },
    },
    KindInfo {
        name: LOG_FILTER_NAME_KIND,
        class: KindClass::Content,
        summary: "lower-cased author name behind a log-filter fingerprint",
        rederive: Rederive::No("rewritten by `rederive --kind log-filter-v1`"),
        drop: DropPolicy::Refused(
            "log-filter-v1 names its authors by these rows; drop log-filter-v1, which removes both",
        ),
    },
    KindInfo {
        name: GIT_BLOB_KIND,
        class: KindClass::Content,
        summary: "git id of one blob (ADR 0090)",
        rederive: Rederive::No(GIT_REDERIVE),
        drop: DropPolicy::Refused(GIT_DROP),
    },
    KindInfo {
        name: GIT_TREE_KIND,
        class: KindClass::Content,
        summary: "git id of one tree node (ADR 0090)",
        rederive: Rederive::No(GIT_REDERIVE),
        drop: DropPolicy::Refused(GIT_DROP),
    },
    KindInfo {
        name: GIT_COMMIT_KIND,
        class: KindClass::PerChangeset,
        summary: "git commit id of the changeset under the store's commit style (ADR 0090)",
        rederive: Rederive::No(GIT_REDERIVE),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[GIT_TREE_KIND, GIT_BLOB_KIND, GIT_OID_KIND],
        },
    },
    KindInfo {
        name: GIT_OID_KIND,
        class: KindClass::Content,
        summary: "the Leep object a git id names, written beside each git id (ADR 0090)",
        rederive: Rederive::No(GIT_REDERIVE),
        drop: DropPolicy::Refused(GIT_DROP),
    },
    KindInfo {
        name: BLOB_KEYFRAMES,
        class: KindClass::Content,
        summary: "whole trigram set of one blob that blob-trigrams-v2 patches are written on \
                  (code search, ADR 0102)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Refused(
            "blob-trigrams-v2 patches are written on these keyframes; drop blob-trigrams-v2, \
             which removes both",
        ),
    },
    KindInfo {
        name: BLOB_TRIGRAMS,
        class: KindClass::Content,
        summary: "trigram set of one blob: whole, or a patch on a keyframe (code search, \
                  ADR 0102)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[BLOB_KEYFRAMES],
        },
    },
    KindInfo {
        name: TREE_KEYFRAMES,
        class: KindClass::Content,
        summary: "whole bloom filter of one directory that tree-trigrams-v2 patches are \
                  written on (code search, ADR 0094)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Refused(
            "tree-trigrams-v2 patches are written on these keyframes; drop tree-trigrams-v2, \
             which removes both",
        ),
    },
    KindInfo {
        name: TREE_TRIGRAMS,
        class: KindClass::Content,
        summary: "bloom filter over the trigrams below one directory: whole, saturated, or a \
                  patch on a keyframe (code search, ADR 0094)",
        rederive: Rederive::Yes,
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[TREE_KEYFRAMES],
        },
    },
    KindInfo {
        name: HISTORY_NODE_KIND,
        class: KindClass::Content,
        summary: "part of a changeset's pack of path-history nodes, after the first",
        rederive: Rederive::No("rewritten by `rederive --kind history-tree-v4`"),
        drop: DropPolicy::Refused(
            "history-tree-v4 rows point at these parts; drop history-tree-v4, which removes both",
        ),
    },
    KindInfo {
        name: BLAME_KIND,
        class: KindClass::PerPath,
        summary: "cached blame of one file at one changeset",
        rederive: Rederive::No(
            "rows are keyed by a hash of (changeset, path) and cannot be listed; \
             use `repair drop --kind blame-v3`, and they are recomputed when asked for",
        ),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: SIGNATURE_KIND,
        class: KindClass::Attestation,
        summary: "a signature a client attached to a changeset",
        rederive: Rederive::No("signatures are not computed from history"),
        drop: DropPolicy::Refused(
            "signatures are attestations clients submitted; they are not computed from \
             history, so a dropped row is gone for good",
        ),
    },
    KindInfo {
        name: REVIEW_KIND,
        class: KindClass::Attestation,
        summary: "a reviewer's verdict on a changeset",
        rederive: Rederive::No("reviews are not computed from history"),
        drop: DropPolicy::Refused(
            "reviews are verdicts people recorded; they are not computed from history, \
             so a dropped row is gone for good",
        ),
    },
    KindInfo {
        name: REVIEW_INDEX_KIND,
        class: KindClass::Bookkeeping,
        summary: "which reviewers reviewed a changeset, for a land to look up",
        rederive: Rederive::No("written by `leep-server index-reviews`"),
        drop: DropPolicy::Allowed {
            first: &[REVIEW_INDEX_COMPLETE_KIND],
            also: &[],
        },
    },
    KindInfo {
        name: REVIEW_INDEX_COMPLETE_KIND,
        class: KindClass::Bookkeeping,
        summary: "that every review has its review-by-changeset-v1 row",
        rederive: Rederive::No("written by `leep-server index-reviews`"),
        drop: DropPolicy::Refused("`leep-server index-reviews --undo` removes it"),
    },
    KindInfo {
        name: REVIEW_SOURCE_KIND,
        class: KindClass::Attestation,
        summary: "which token posted a review, and where it said it came from",
        rederive: Rederive::No("review sources are not computed from history"),
        drop: DropPolicy::Refused(
            "review sources are audit records written with the reviews; they are not \
             computed from history, so a dropped row is gone for good",
        ),
    },
    KindInfo {
        name: DELEGATED_REVIEWER_KIND,
        class: KindClass::Attestation,
        summary: "a delegated identity that posted a review here, and its token's expiry",
        rederive: Rederive::No("written when a delegated identity posts a review"),
        drop: DropPolicy::Refused(
            "the server finds a delegated reviewer's verdicts by these rows; they are not \
             computed from history, so a dropped row hides that reviewer's verdicts",
        ),
    },
    KindInfo {
        name: DELEGATED_ANCESTORS_KIND,
        class: KindClass::Attestation,
        summary: "the tokens a delegated reviewer's token descends from, by its id",
        rederive: Rederive::No("written when a delegated identity posts a review"),
        drop: DropPolicy::Refused(
            "revoking a token by id ends the verdicts of the tokens below it by these rows; \
             they are not computed from history, so without one such a verdict keeps counting",
        ),
    },
    KindInfo {
        name: CHECK_KIND,
        class: KindClass::Attestation,
        summary: "the newest result of one check (CI) on a changeset",
        rederive: Rederive::No("check results are not computed from history; rerun the check"),
        // CI reproduces a result by running the check again, so dropping
        // them is how an operator unpins changesets they keep from GC.
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: CREATED_BY_KIND,
        class: KindClass::Attestation,
        summary: "which token created a changeset, written with it",
        rederive: Rederive::No("creators are not computed from history"),
        drop: DropPolicy::Refused(
            "the creator of a changeset is recorded once, when it is stored; it is not \
             computed from history, so a dropped row is gone for good",
        ),
    },
    KindInfo {
        name: SQUASH_OF_KIND,
        class: KindClass::Attestation,
        summary: "which changesets a squash holds, written with it (ADR 0129)",
        rederive: Rederive::No("the squashed history is not in the squash's own history"),
        drop: DropPolicy::Refused(
            "what a squash holds is recorded once, when it is stored, from a claim the \
             server checked; it is not computed from history, so a dropped row is gone \
             for good and merges of branches stacked on the squash conflict again",
        ),
    },
    KindInfo {
        name: SQUASH_LOOKS_KIND,
        class: KindClass::Attestation,
        summary: "the author, time and message hash of each changeset a squash holds, \
                  written with it (ADR 0138)",
        rederive: Rederive::No("what a squash holds may be swept since"),
        drop: DropPolicy::Refused(
            "written once, with the squash; without it a land cannot compare a changeset \
             the squash holds once that changeset is swept, and replays a pick that may \
             bring back a reverted change",
        ),
    },
    KindInfo {
        name: SQUASH_HELD_KIND,
        class: KindClass::Bookkeeping,
        summary: "the squashes that hold a changeset, from their squash-of-v1 rows (ADR 0129)",
        rederive: Rederive::No("built from squash-of-v1 rows by `leep-server index-squash-holds`"),
        drop: DropPolicy::Refused(
            "merges read it to find a squash from the side that holds what it squashed; \
             after a drop, run `leep-server index-squash-holds` to build it again",
        ),
    },
    KindInfo {
        name: SQUASH_HELD_COMPLETE_KIND,
        class: KindClass::Bookkeeping,
        summary: "the marker that every squash-of-v1 row has its squash-held-v1 entries",
        rederive: Rederive::No("set by `leep-server index-squash-holds`"),
        drop: DropPolicy::Refused(
            "without it no squash row counts in a merge; `leep-server \
             index-squash-holds` sets it again",
        ),
    },
    KindInfo {
        name: REBASED_ORIGIN_KIND,
        class: KindClass::Bookkeeping,
        summary: "link from a server-made rebased copy to the changeset it came from",
        rederive: Rederive::No("written by rebase; it cannot be recomputed"),
        drop: DropPolicy::Refused(
            "written by rebase to link a server-made copy to its original; it cannot be \
             recomputed from history, and land retries and signature lookups depend on it",
        ),
    },
    KindInfo {
        name: GIT_STYLE_KIND,
        class: KindClass::Bookkeeping,
        summary: "the store's git commit style, chosen once (ADR 0090)",
        rederive: Rederive::No("the commit style is a choice, not derived"),
        // The way out of a wrong choice: every id derived under the style
        // goes with it, so none survives under another.
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[GIT_COMMIT_KIND, GIT_TREE_KIND, GIT_BLOB_KIND, GIT_OID_KIND],
        },
    },
    KindInfo {
        name: BLOB_CLAIM,
        class: KindClass::Bookkeeping,
        summary: "when a client was last told a blob exists",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(GC_REFUSAL),
    },
    KindInfo {
        name: BLOB_CONDEMNED,
        class: KindClass::Bookkeeping,
        summary: "when garbage collection condemned a blob",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(GC_REFUSAL),
    },
    KindInfo {
        name: BLOB_RESCUE,
        class: KindClass::Bookkeeping,
        summary: "the condemnation an upload answered",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(GC_REFUSAL),
    },
    KindInfo {
        name: BLOB_DOOM,
        class: KindClass::Bookkeeping,
        summary: "state of a blob's delete handshake",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(GC_REFUSAL),
    },
    KindInfo {
        name: BLOB_DOOM_SEEN,
        class: KindClass::Bookkeeping,
        summary: "when a collect first saw a blob deleted (its fence rows go 30 days later)",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(GC_REFUSAL),
    },
    KindInfo {
        name: CS_CONDEMNED,
        class: KindClass::Bookkeeping,
        summary: "when garbage collection condemned an unreachable changeset",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(CS_GC_REFUSAL),
    },
    KindInfo {
        name: CS_RESCUE,
        class: KindClass::Bookkeeping,
        summary: "the condemnation a writer answered by naming the changeset",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(CS_GC_REFUSAL),
    },
    KindInfo {
        name: CS_DOOM,
        class: KindClass::Bookkeeping,
        summary: "state of a changeset's delete handshake",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(CS_GC_REFUSAL),
    },
    KindInfo {
        name: crate::changeset_sweep::CS_TOMBSTONE,
        class: KindClass::Bookkeeping,
        summary: "when the changeset sweep deleted a changeset, and its root tree",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(
            "gc --full keeps the root trees of changesets deleted within --backup-fence \
             (ADR 0059); dropping tombstones can delete tree nodes a backup in flight needs",
        ),
    },
    KindInfo {
        name: GC_FENCE_ACTIVE,
        class: KindClass::Bookkeeping,
        summary: "when the current changeset condemnation round began, or 0",
        rederive: Rederive::No("garbage collection state is not derived"),
        drop: DropPolicy::Refused(CS_GC_REFUSAL),
    },
    KindInfo {
        name: CS_REACH,
        class: KindClass::Bookkeeping,
        summary: "changesets a ref or ref log entry reaches, for changeset garbage collection",
        rederive: Rederive::No("rewritten by the next changeset reachability mark with --full"),
        drop: DropPolicy::Refused(
            "the reachability mark stops walking at a changeset with a row (ADR 0059); \
             dropping part of the kind can leave a row whose ancestry lost its rows",
        ),
    },
    KindInfo {
        name: GC_MARK,
        class: KindClass::Bookkeeping,
        summary: "what earlier garbage collection marks covered",
        rederive: Rederive::No("`leep-server gc --full` walks all of history and rewrites it"),
        drop: DropPolicy::Refused(
            "incremental garbage collection stops walking at a marked tree node (ADR 0033); \
             dropping part of the kind can leave a row whose subtree lost its rows, and the \
             next collect would delete blobs a changeset references",
        ),
    },
    KindInfo {
        name: crate::derived_segments::MANIFEST_KIND,
        class: KindClass::Bookkeeping,
        summary: "the manifests of derived segments in the blob store, one per family, which \
                  hold skiplist, history-tree-v4, generation, last_merge-v1, root_tree and \
                  log-filter-v1 values (ADR 0104, 0105)",
        rederive: Rederive::No(
            "the next derived-segments pass seals the rows again; segment values are \
             checked and rederived as the kinds they hold",
        ),
        drop: DropPolicy::Refused(
            "after --derived-segments retire it names the only copy of deleted rows; drop \
             the kinds the segments hold instead, which also stops the segments answering \
             for them",
        ),
    },
    KindInfo {
        name: GC_MARK_SEGMENTS,
        class: KindClass::Bookkeeping,
        summary: "the manifest of garbage collection mark segments in the blob store",
        rederive: Rederive::No("`leep-server gc --full` walks all of history and replaces it"),
        drop: DropPolicy::Refused(
            "it says whether the gc-mark-v1 rows still count (ADR 0103); without it a gc \
             would trust rows that may be half deleted",
        ),
    },
];

/// Kinds an older version wrote and this one neither reads nor writes. Their
/// rows are garbage here but an older server sharing the store still uses
/// them, so they stay until an operator runs `repair drop` on them, the only
/// command that accepts these names.
static RETIRED: &[KindInfo] = &[
    KindInfo {
        name: "history-tree-v1",
        class: KindClass::PerChangeset,
        summary: "path-history roots of the whole-node encoding, replaced by history-tree-v2 \
                  (ADR 0027) and then history-tree-v3 (ADR 0037)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &["history-node-v1"],
        },
    },
    KindInfo {
        name: "history-node-v1",
        class: KindClass::Content,
        summary: "whole path-history nodes, replaced by history-node-v2 (ADR 0027)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Refused(
            "history-tree-v1 rows point at these nodes; drop history-tree-v1, which removes both",
        ),
    },
    KindInfo {
        name: "history-tree-v2",
        class: KindClass::PerChangeset,
        summary: "path-history roots of the chunked encoding without patches, replaced by \
                  history-tree-v3 (ADR 0037)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &["history-node-v2"],
        },
    },
    KindInfo {
        name: "history-node-v2",
        class: KindClass::Content,
        summary: "chunked path-history nodes without patches, replaced by history-node-v3 \
                  (ADR 0037)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Refused(
            "history-tree-v2 rows point at these nodes; drop history-tree-v2, which removes both",
        ),
    },
    KindInfo {
        name: "history-tree-v3",
        class: KindClass::PerChangeset,
        summary: "path-history roots of the content-addressed encoding, one row per node, \
                  replaced by history-tree-v4 packs (ADR 0045)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &["history-node-v3"],
        },
    },
    KindInfo {
        name: "history-node-v3",
        class: KindClass::Content,
        summary: "content-addressed path-history nodes, chunks and patches, replaced by \
                  history-node-v4 packs (ADR 0045)",
        rederive: Rederive::No("retired; this version derives history-tree-v4 instead"),
        drop: DropPolicy::Refused(
            "history-tree-v3 rows point at these nodes; drop history-tree-v3, which removes both",
        ),
    },
    KindInfo {
        name: "blame",
        class: KindClass::PerPath,
        summary: "cached blames over first parents only, replaced by blame-v2, which follows \
                  renames and merged branches (ADR 0065)",
        rederive: Rederive::No("retired; this version caches blame-v3 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: "blame-v2",
        class: KindClass::PerPath,
        summary: "cached blames that could credit lines to a merged branch's changesets \
                  wrongly, replaced by blame-v3 (ADR 0065)",
        rederive: Rederive::No("retired; this version caches blame-v3 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: RETIRED_TREE_TRIGRAMS,
        class: KindClass::Content,
        summary: "whole bloom filters over the trigrams below one directory, replaced by \
                  tree-trigrams-v2 patches on keyframes (ADR 0094)",
        rederive: Rederive::No("retired; this version derives tree-trigrams-v2 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
    KindInfo {
        name: RETIRED_BLOB_TRIGRAMS,
        class: KindClass::Content,
        summary: "whole trigram sets of one blob, replaced by blob-trigrams-v2 patches on \
                  keyframes (ADR 0102); still read for a blob without a blob-trigrams-v2 row",
        rederive: Rederive::No("retired; this version derives blob-trigrams-v2 instead"),
        drop: DropPolicy::Allowed {
            first: &[],
            also: &[],
        },
    },
];

/// Every kind, in dependency order.
pub fn kinds() -> &'static [KindInfo] {
    KINDS
}

/// Kinds an older version wrote and this one no longer uses, oldest first.
/// Only `repair drop` and `upgrade-index` act on them.
pub fn retired() -> &'static [KindInfo] {
    RETIRED
}

pub fn lookup(name: &str) -> Option<&'static KindInfo> {
    KINDS.iter().find(|k| k.name == name)
}

/// Comma-separated names, for error messages.
pub fn names() -> String {
    KINDS.iter().map(|k| k.name).collect::<Vec<_>>().join(", ")
}

/// The kinds whose rows `kind`'s recomputation reads. Checking or rewriting
/// `kind` alone would compare against rows that may be damaged, so a pass
/// includes these.
pub fn dependencies(kind: &str) -> &'static [&'static str] {
    if kind == Skiplist::NAME || kind == LastMerge::NAME {
        &[Generation::NAME]
    } else if kind == HistoryTree::NAME {
        // A merge's history starts from its merge base, which the walk
        // finds through the last merges.
        &[
            Generation::NAME,
            Skiplist::NAME,
            LastMerge::NAME,
            RootTree::NAME,
        ]
    } else if kind == LogFilterIndex::NAME {
        &[Generation::NAME, Skiplist::NAME, LastMerge::NAME]
    } else if kind == TREE_TRIGRAMS {
        &[BLOB_KEYFRAMES, BLOB_TRIGRAMS, TREE_KEYFRAMES]
    } else if kind == TREE_KEYFRAMES {
        &[BLOB_KEYFRAMES, BLOB_TRIGRAMS]
    } else if kind == BLOB_TRIGRAMS {
        &[BLOB_KEYFRAMES]
    } else if kind == GIT_COMMIT_KIND {
        &[RootTree::NAME, GIT_TREE_KIND, GIT_BLOB_KIND]
    } else if kind == GIT_TREE_KIND {
        &[GIT_BLOB_KIND]
    } else {
        &[]
    }
}

/// `selected` plus everything it depends on, deduplicated, in table order.
pub fn with_dependencies(selected: &[&str]) -> Vec<&'static str> {
    KINDS
        .iter()
        .filter(|k| {
            selected
                .iter()
                .any(|s| *s == k.name || dependencies(s).contains(&k.name))
        })
        .map(|k| k.name)
        .collect()
}

/// Look `name` up for `repair drop`, or say why it may not be dropped.
pub fn check_droppable(name: &str) -> Result<&'static KindInfo, Error> {
    if name == "ref_log" {
        return Err(Error::Invalid(
            "ref_log is not derived data: it is the only record of how refs moved \
             and cannot be dropped"
                .into(),
        ));
    }
    let info = lookup(name)
        .or_else(|| RETIRED.iter().find(|k| k.name == name))
        .ok_or_else(|| {
            Error::Invalid(format!("unknown kind {name:?}; known kinds: {}", names()))
        })?;
    match info.drop {
        DropPolicy::Allowed { .. } => Ok(info),
        DropPolicy::Refused(why) => Err(Error::Invalid(format!("refusing to drop {name}: {why}"))),
    }
}

/// Look `name` up for `repair rederive`, or say what to do instead.
pub fn check_rederivable(name: &str) -> Result<&'static KindInfo, Error> {
    let info = lookup(name).ok_or_else(|| {
        Error::Invalid(format!("unknown kind {name:?}; known kinds: {}", names()))
    })?;
    match info.rederive {
        Rederive::Yes => Ok(info),
        Rederive::No(why) => Err(Error::Invalid(format!("cannot rederive {name}: {why}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_dependencies_come_first() {
        for (i, k) in KINDS.iter().enumerate() {
            assert!(KINDS[..i].iter().all(|o| o.name != k.name), "{}", k.name);
            for d in dependencies(k.name) {
                let at = KINDS.iter().position(|o| o.name == *d).expect("known kind");
                assert!(at < i, "{d} must precede {}", k.name);
            }
        }
    }

    #[test]
    fn dependencies_expand_in_table_order() {
        assert_eq!(
            with_dependencies(&[HistoryTree::NAME]),
            [
                Generation::NAME,
                Skiplist::NAME,
                LastMerge::NAME,
                RootTree::NAME,
                HistoryTree::NAME
            ]
        );
        assert_eq!(with_dependencies(&[BLAME_KIND]), [BLAME_KIND]);
    }

    /// A kind that goes first vouches for the rows of the kind naming it:
    /// it is a known kind, never also among the kinds that go with it, and
    /// goes first of nothing itself, so two walks are always enough.
    #[test]
    fn kinds_that_go_first_are_markers_of_other_kinds() {
        let mut seen = 0;
        for k in KINDS.iter().chain(RETIRED) {
            let DropPolicy::Allowed { first, also } = k.drop else {
                continue;
            };
            for f in first {
                seen += 1;
                let info = lookup(f).unwrap_or_else(|| panic!("{f} is not a kind"));
                assert_ne!(info.name, k.name);
                assert!(!also.contains(f), "{f} both first and with {}", k.name);
                assert!(
                    !matches!(info.drop, DropPolicy::Allowed { first, .. } if !first.is_empty()),
                    "{f} has kinds of its own to go first"
                );
            }
        }
        assert!(seen > 0, "the review index's marker goes first");
    }

    #[test]
    fn only_rederivable_kinds_may_be_dropped() {
        for k in KINDS {
            let droppable = check_droppable(k.name).is_ok();
            let attestation_or_state =
                matches!(k.class, KindClass::Attestation | KindClass::Bookkeeping);
            assert_eq!(
                droppable,
                (!attestation_or_state || k.name == CHECK_KIND)
                    && k.name != HISTORY_NODE_KIND
                    && k.name != LOG_FILTER_NAME_KIND
                    && k.name != crate::search::KEYFRAME_KIND
                    && k.name != crate::search::BLOB_KEYFRAME_KIND
                    // Dropped with `git-commit-v1`, all four together.
                    && ![GIT_BLOB_KIND, GIT_TREE_KIND, GIT_OID_KIND].contains(&k.name)
                    // The one choice that may be undone, with every id under it.
                    || k.name == GIT_STYLE_KIND
                    // Written again by `index-reviews`, and only read with
                    // its marker, which a drop removes first.
                    || k.name == leep_core::review_index::REVIEW_INDEX_KIND
            );
        }
        assert!(check_droppable("ref_log").is_err());
        assert!(check_droppable("no-such-kind").is_err());
        // Retired kinds can only be dropped, and only together.
        let old = check_droppable("history-tree-v1").unwrap();
        assert_eq!(
            old.drop,
            DropPolicy::Allowed {
                first: &[],
                also: &["history-node-v1"]
            }
        );
        assert!(check_droppable("history-node-v1").is_err());
        assert!(check_rederivable("history-tree-v1").is_err());
        assert!(lookup("history-tree-v1").is_none());
        let v2 = check_droppable("history-tree-v2").unwrap();
        assert_eq!(
            v2.drop,
            DropPolicy::Allowed {
                first: &[],
                also: &["history-node-v2"]
            }
        );
        assert!(check_droppable("history-node-v2").is_err());
        assert!(check_rederivable("history-tree-v2").is_err());
        assert!(lookup("history-tree-v2").is_none());
        let v3 = check_droppable("history-tree-v3").unwrap();
        assert_eq!(
            v3.drop,
            DropPolicy::Allowed {
                first: &[],
                also: &["history-node-v3"]
            }
        );
        assert!(check_droppable("history-node-v3").is_err());
        assert!(check_rederivable("history-tree-v3").is_err());
        assert!(lookup("history-tree-v3").is_none());
        assert_eq!(HistoryTree::NAME, "history-tree-v4");
    }
}
