//! Leep core: the data model and storage contracts shared by every Leep crate.
//!
//! Everything a changeset refers to is immutable and content-addressed, so any
//! layer may cache it forever. The only mutable history state is refs, which
//! change by compare-and-swap; coordination state ([`coord`], ADR 0095) is
//! advisory and expiring, and never changes a land. See
//! `docs/ARCHITECTURE.md`.

pub mod agent;
pub mod api;
pub mod blob_batch;
pub mod build;
pub mod changeset;
pub mod check;
pub mod coord;
mod coord_memory;
pub mod cpu_step;
pub mod error;
pub mod fsync;
pub mod hash;
pub mod heap_size;
#[cfg(feature = "clap")]
pub mod help_env;
pub mod intern;
pub mod lane;
pub mod lineage;
pub mod memory;
pub mod path;
pub mod prefix;
pub mod redact;
pub mod refname;
pub mod rename;
pub mod review;
pub mod review_index;
pub mod review_request;
pub mod revision;
pub mod scratch;
pub mod signature;
pub mod squash_of;
pub mod stdout;
pub mod store;
pub mod submit;
pub mod text_merge;
pub mod tree;
pub mod version;

pub use changeset::{Changeset, ChangesetId, FileChange, FileKind};
pub use error::{Error, Result};
pub use hash::Hash;
pub use path::RepoPath;
pub use store::{
    check_derived_swaps, check_land_key, check_ref_chain, land_id_taken, BlobMeta, BlobStore,
    DeleteStep, DerivedRow, DerivedSwap, LandId, LandKey, LandRecord, Lease, LeaseClaim, LeaseKey,
    LeaseTiming, MetaStore, RefLogEntry, RefStep, RefUpdateContext, RowCount, WriteGuard,
    CAS_DERIVED_BATCH, GC_LEASE_NAME, GC_LEASE_SCOPE, INDEX_LEASE_SCOPE, LAND_LEASE_SCOPE,
};
pub use tree::{TreeEntry, TreeNode};
