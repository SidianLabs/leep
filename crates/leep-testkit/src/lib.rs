//! Fault injection for the storage traits (ADR 0021). A dev-dependency only:
//! no shipped binary links it, so injection can never be switched on in
//! production.
//!
//! Wrap any store in [`FaultyBlobStore`] or [`FaultyMetaStore`] and drive it
//! with a seeded [`FaultPlan`]. The same seed and the same sequence of calls
//! inject the same faults, so a failing run replays from its printed seed.
//!
//! [`budget::Budget`] counts what a flow asks of both stores, for the
//! operation budget tests (ADR 0081).
//!
//! [`wait::wait_for`] and [`wait::Backstop`] end a test's wait on progress,
//! with one wall-clock backstop, rather than on a count of ticks.

mod blob;
pub mod budget;
mod meta;
mod plan;
mod rng;
pub mod wait;

pub use blob::FaultyBlobStore;
pub use budget::{Budget, Limit, Usage};
pub use meta::FaultyMetaStore;
pub use plan::{is_injected, Fault, FaultPlan, Injected, Op};
pub use rng::{cancel_after_polls, Rng};
pub use wait::{wait_for, Backstop};
