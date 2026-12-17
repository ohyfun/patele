//! Per-platform [`crate::transport::Channel`] implementations.
//!
//! patelebot ships exactly ONE production chat platform — **Telegram**
//! (long-polling `getUpdates`, no webhook server, no public URL).
//!
//! - `mock` is always built (used by tests).
//! - `ws` is a local WebSocket transport for e2e/dev smoke tests.
//! - `telegram` is gated behind the `telegram` cargo feature (on by
//!   default) so the provider tree stays explicit.

pub mod mock;
pub mod ws;

#[cfg(feature = "telegram")]
pub mod telegram;
