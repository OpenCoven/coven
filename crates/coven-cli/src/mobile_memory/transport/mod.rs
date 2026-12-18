//! Host-only policy, persistence and migration for the shared mobile channel.
pub use coven_mobile_transport::*;
pub mod authority;
pub mod migration;
pub mod storage;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
