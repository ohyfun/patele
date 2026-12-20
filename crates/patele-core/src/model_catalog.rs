//! Advisory vendor model catalog cache.
//!
//! The authority lives in `patele-harness` because the adapters that capture
//! the vendor handshakes are below `patele-core` in the dependency graph.

pub use patele_harness::model_catalog::*;
