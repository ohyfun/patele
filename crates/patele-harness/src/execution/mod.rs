//! Execution support modules shared by concrete harness adapters.
//!
pub mod delegation;
pub mod error_text;
pub mod experience;
pub mod fs_atomic;
pub mod host_channel;
pub mod journal;
pub mod mcp_config;
pub mod pi_cli_guard;
pub mod pi_rpc;
pub mod pi_sessions;
pub mod pi_settings;
pub mod pi_turns_sync;
pub mod process_inspect;
pub mod progress_bridge;
pub mod remote_exec;
pub mod satellite_exec;
pub mod session_body;
pub mod session_meta;
pub mod session_recovery;
pub mod session_status;
pub mod title_sync;
pub mod transcript_tail;
pub mod turn_status;
pub mod turns_mirror;
pub mod vendor_pids;

/// The error a vendor's refusal of an EXPLICIT spawn-time pick must produce.
///
/// Policy, not sugar: a caller who NAMED a model or an effort gets that
/// session or an error — never a session quietly running on something else.
/// (Asking for nothing still means nothing is sent, and the vendor's own
/// default holds — that is what an omitted field means everywhere in
/// patele.)
pub fn spawn_pick_refused(
    what: &str,
    value: &str,
    err: impl std::fmt::Display,
) -> crate::HarnessError {
    crate::HarnessError::SpawnFailed(format!(
        "vendor refused spawn-time {what} `{value}`: {err} \
         (omit {what} to run on the vendor's own default)"
    ))
}
