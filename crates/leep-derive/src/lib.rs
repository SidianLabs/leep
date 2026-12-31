//! Leep derived data and repository operations.
//!
//! [`Repo`] wraps a `BlobStore` and a `MetaStore` and implements everything the
//! server exposes: changeset creation, trees, history, diff, blame, merge,
//! rebase, land and code search. Full trees, generation numbers, ancestry
//! indexes, blame and search indexes are derived data (see [`derived`] and
//! [`search`]) computed from parents or content and cached in the
//! `MetaStore`. [`gc`] collects unreferenced blobs. See
//! `docs/ARCHITECTURE.md`.

pub mod addressed;
mod ancestry;
mod batched_reads;
mod blame;
mod blame_flight;
mod blame_follow;
pub mod blame_warm;
mod cache_cost;
#[cfg(test)]
mod cache_cost_tests;
pub mod carry;
pub mod changeset_gc;
pub mod changeset_reach;
pub mod changeset_sweep;
pub mod checks;
mod comments;
mod conflict_renames;
#[cfg(test)]
mod conflict_renames_tests;
pub mod context;
mod cursor;
pub mod derived;
pub mod derived_segments;
mod dry_run;
pub mod events;
mod filter_log;
pub mod gc;
pub mod gc_lease;
pub mod gc_segments;
pub mod gc_unreachable;
pub mod git_map;
mod history;
pub mod indexing;
pub mod integrity;
mod land;
mod land_check;
pub mod land_coord;
mod land_damaged_origin;
mod land_fast;
mod land_order;
mod land_parent_scan;
pub mod land_priority;
mod land_split;
mod land_stack;
mod land_stage;
mod land_window;
mod landed_copies;
pub mod lazy_tree;
pub mod line_log;
mod merge;
pub mod notes;
pub mod notes_view;
pub mod notices;
pub mod owners;
pub mod pack_order;
mod path_ahead;
mod path_history;
mod prefetch;
mod read_load;
pub mod read_stats;
pub mod reads;
mod renames;
mod repo;
pub mod review;
mod review_index;
mod review_main_line;
pub mod review_overlaps;
mod review_requests;
mod reviews;
mod revision;
pub mod search;
pub mod sessions;
mod signatures;
#[cfg(test)]
mod squash_bases_tests;
#[cfg(test)]
mod squash_held_tests;
#[cfg(test)]
mod squash_looks_tests;
mod squash_of;
#[cfg(test)]
mod squash_of_tests;
#[cfg(test)]
mod squash_skip_tests;
mod text_merge;
mod tree_ops;
pub mod warm;
pub mod write_batch;

#[cfg(test)]
mod blame_tests;
#[cfg(test)]
mod bounded_tests;
#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod conflict_split_tests;
#[cfg(test)]
mod context_notes_tests;
#[cfg(test)]
mod context_tests;
#[cfg(test)]
mod criss_cross_tests;
#[cfg(test)]
mod damaged_ancestry_tests;
#[cfg(test)]
mod damaged_origin_reads_tests;
#[cfg(test)]
mod damaged_root_tree_tests;
#[cfg(test)]
mod deep_blame_tests;
#[cfg(test)]
mod derive_walk_tests;
#[cfg(test)]
mod empty_copy_tests;
#[cfg(test)]
mod events_tests;
#[cfg(test)]
mod fault_tests;
#[cfg(test)]
mod flush_tests;
#[cfg(test)]
mod generation_check_tests;
#[cfg(test)]
mod git_map_tests;
#[cfg(test)]
mod index_lease_tests;
#[cfg(test)]
mod land_batch_tests;
#[cfg(test)]
mod land_check_tests;
#[cfg(test)]
mod land_coord_tests;
#[cfg(test)]
mod land_damaged_origin_tests;
#[cfg(test)]
mod land_fast_tests;
#[cfg(test)]
mod land_order_tests;
#[cfg(test)]
mod land_pipeline_tests;
#[cfg(test)]
mod land_report_tests;
#[cfg(test)]
mod land_stack_tests;
#[cfg(test)]
mod land_swept_origin_tests;
#[cfg(test)]
mod land_window_tests;
#[cfg(test)]
mod landed_copy_tests;
#[cfg(test)]
mod lazy_tree_tests;
#[cfg(test)]
mod merge_limit_tests;
#[cfg(test)]
mod no_false_conflicts_tests;
#[cfg(test)]
mod notes_view_tests;
#[cfg(test)]
mod notices_tests;
#[cfg(test)]
mod page_tests;
#[cfg(test)]
mod parent_scan_tests;
#[cfg(test)]
mod path_page_tests;
#[cfg(test)]
mod paths_tests;
#[cfg(test)]
mod reapplied_tests;
#[cfg(test)]
mod rebase_onto_tests;
#[cfg(test)]
mod ref_move_rescue_tests;
#[cfg(test)]
mod review_overlaps_tests;
#[cfg(test)]
mod review_refs_tests;
#[cfg(test)]
mod scope_maint_tests;
#[cfg(test)]
mod scope_tests;
#[cfg(test)]
mod sessions_equivalence_tests;
#[cfg(test)]
mod stack_join_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify_lazy_tests;
#[cfg(test)]
mod write_batch_tests;

pub use blame::BlameLimits;
pub use blame_flight::{BlameHold, GiveBack};
/// The comment lexer, public only so the fuzz harness can check it directly.
#[doc(hidden)]
pub use comments::{strip_comments, strip_comments_unchecked};
pub use cursor::MAX_CURSOR_CHARS;
pub use history::{ExtraMatch, LogEntry, LogFilter, LogPage, LogParams};
pub use land::{
    LandFacts, LandQueueBound, GIT_MIRROR_OPERATION, MAX_BATCH, MAX_BATCH_LIFETIME,
    MAX_BATCH_REPLAY, MAX_MOVE_TIME, MIN_QUEUE_BATCHES,
};
pub use land_check::{first_blocker_awaits_approval, LandCheck};
pub use land_fast::{ConflictPolicy, LandConflicts};
pub use renames::{rename_permits, rename_slots};
pub use repo::{
    changeset_id, default_derive_jobs, CacheUsage, PrefixMatch, Repo, DEFAULT_CACHE_BYTES,
    MAX_DEFAULT_DERIVE_JOBS, MAX_PREFIX_CANDIDATES,
};
pub use review_index::FillReport;
pub use search::{SearchIndexReport, SearchQuery};
pub use signatures::{LandPolicy, PolicySet, REBASED_ORIGIN_KIND};
pub use squash_of::LooksBackfill;
pub use write_batch::WriteBatch;

/// The byte prefixes of the segment blobs this crate writes to the blob
/// store (`leep:<kind>\0` of derived-segment index and data blobs and of
/// GC mark segments). The server's repacks leave loose objects that start
/// with one of them loose when no walk lists them (ADR 0108): compressed
/// already, never a delta base and short-lived, so GC deletes their bytes
/// at once instead of tombstoning them in a pack.
pub fn segment_blob_prefixes() -> Vec<Vec<u8>> {
    [
        gc_segments::SEGMENT_KIND,
        derived_segments::codec::INDEX_KIND,
        derived_segments::codec::DATA_KIND,
    ]
    .iter()
    .map(|kind| {
        let mut p = leep_core::hash::OBJECT_DOMAIN.to_vec();
        p.extend_from_slice(kind.as_bytes());
        p.push(0);
        p
    })
    .collect()
}

/// The benches' synthetic late-Linux-shaped history, for tests.
#[cfg(test)]
#[path = "../benches/support/wide_history.rs"]
mod wide_history;
#[cfg(test)]
extern crate self as leep_derive;
