//! `leep`: command-line client for Leep.
//!
//! Depends only on `leep-core` for types; everything else is spoken over the
//! HTTP API documented in `leep_core::api`.

// Output goes through `leep_core::outln!`, which exits quietly when the
// reader of stdout has gone instead of panicking like `println!`.
#![warn(clippy::print_stdout)]

pub mod agent_env;
pub mod answer;
pub mod bisect;
pub mod cache;
pub mod cache_gc;
pub mod changes;
pub mod cli;
pub mod client;
pub mod commands;
pub mod conflicts_first;
pub mod credentials;
pub mod error;
pub mod fmt;
pub mod folder_session;
pub mod graph;
pub mod held_squash;
pub mod help;
pub mod identity;
pub mod landed;
pub mod markers;
pub mod materialize;
pub mod notices;
pub mod outside;
pub mod overlay;
pub mod own_commits;
pub mod patch;
pub mod paths;
pub mod private;
pub mod profiles;
pub mod records;
pub mod redirect;
pub mod release;
pub mod saved;
pub mod server_match;
pub mod sign;
pub mod skew;
pub mod skipped_land;
pub mod snapshot;
pub mod source_items;
pub mod stacked;
pub mod state;
pub mod status;
pub mod term;
pub mod tree_hash;
pub mod wc_lock;
