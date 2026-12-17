//! Advisory vendor model catalog cache.
//!
//! The authority lives in `patelebot-harness` because the adapters that capture
//! the vendor handshakes are below `patelebot-core` in the dependency graph.

pub use patelebot_harness::model_catalog::*;
