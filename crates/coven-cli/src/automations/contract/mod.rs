//! Typed projections of the published Coven Automations v1 protocol.

pub mod canonical_json;
// Conformance results are verified here; no runner or production trust root is
// supplied by this contract slice.
#[allow(dead_code)]
pub mod conformance;
// The separately advertised authority companion remains a projection and
// validation seam until dispatch adapters land.
#[allow(dead_code)]
pub mod authority;
// The typed envelope is part of the public contract before routing lands.
#[allow(dead_code)]
pub mod error;
pub mod events;
pub mod migration;
// This receiving contract intentionally has no production verifier or runtime
// producer until a later adapter slice wires one.
#[allow(dead_code)]
pub mod runtime_terminal_evidence;
// These projections are intentionally available to the following protocol slices.
pub mod psyche;
#[allow(dead_code)]
pub mod types;

pub use canonical_json::{canonicalize, canonicalize_without_integrity, sha256_digest, sha256_hex};
pub use types::{AutomationDefinition, AutomationReceipt, EventEnvelope};

#[cfg(test)]
mod authority_tests;
