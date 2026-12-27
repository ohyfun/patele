//! HarnessAdapter trait contract tests (pi-only fork).
//!
//! The upstream suite exercised one adapter per vendor
//! (ClaudeBgAdapter / CodexExecAdapter / ClaudeTuiAdapter /
//! CodexAppServerAdapter). This fork drives pi only, so coverage here
//! is:
//!
//! 1. trait signature compile-time guarantee — `PiRpcAdapter`
//!    satisfies the full trait contract (5 async lifecycle methods +
//!    `name` + `vendor` + the no-default `handle_directive` +
//!    `thread_status`). A future adapter that forgets either fails to
//!    compile here — the anti-silent-downgrade lock.
//! 2. `adapter_names_are_stable_strings` — the adapter's `name()` is a
//!    stable wire string.
//! 3. `adapter_vendor_routing` — `vendor()` reports `AgentVendor::Pi`.
//! 4. `AgentVendor` serde round-trip + lowercase wire format.
//! 5. `SessionHandle::from_thread_handle` translation (orchestrator
//!    boundary correctness).

use std::path::Path;
use std::sync::Arc;

use patele_harness::{
    AgentVendor, ExecutionMode, HarnessAdapter, PiRoleDocument, PiRpcAdapter, SessionHandle,
    ThreadHandle, PI_RPC_ADAPTER_NAME,
};

fn role_reader() -> patele_harness::PiRoleReader {
    Arc::new(|_project_dir: &Path, _role: &str| Ok(None::<PiRoleDocument>))
}

// =====================================================================
// 1. trait signature compile-time guarantee
// =====================================================================

#[test]
fn trait_signature_compile_time_guarantee() {
    // If this compiles, the adapter satisfies the full trait contract:
    // 5 async lifecycle + name + vendor PLUS the no-default
    // `handle_directive` + `thread_status`.
    fn assert_trait_impl<T: HarnessAdapter>() {}
    assert_trait_impl::<PiRpcAdapter>();
}

// =====================================================================
// 2. adapter name / vendor routing
// =====================================================================

#[test]
fn adapter_names_are_stable_strings() {
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    assert_eq!(adapter.name(), PI_RPC_ADAPTER_NAME);
    assert_eq!(adapter.name(), "pi-rpc");
}

#[test]
fn adapter_vendor_routing() {
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    assert_eq!(adapter.vendor(), AgentVendor::Pi);
}

// =====================================================================
// 3. AgentVendor serde
// =====================================================================

#[test]
fn agent_vendor_serde_round_trip() {
    let v = AgentVendor::Pi;
    let s = serde_json::to_string(&v).unwrap();
    let back: AgentVendor = serde_json::from_str(&s).unwrap();
    assert_eq!(back, v);
}

#[test]
fn agent_vendor_serde_lowercase_wire_format() {
    let s = serde_json::to_string(&AgentVendor::Pi).unwrap();
    assert_eq!(s, "\"pi\"");
    let back: AgentVendor = serde_json::from_str("\"pi\"").unwrap();
    assert_eq!(back, AgentVendor::Pi);
}

// =====================================================================
// 4. SessionHandle::from_thread_handle translation
// =====================================================================

#[test]
fn session_handle_from_thread_handle_parity() {
    let h = ThreadHandle {
        vendor: AgentVendor::Pi,
        mode: ExecutionMode::InProc,
        identity: "pi-session-1".into(),
        started_at: chrono::Utc::now(),
        raw_extras: serde_json::json!({
            "tmux_session": "px-sess",
            "pid": 4242u64,
        }),
    };
    let s = SessionHandle::from_thread_handle(&h, "sid-1");
    assert_eq!(s.sid, "sid-1");
    assert_eq!(s.tmux_session, "px-sess");
    assert_eq!(s.pid, Some(4242));
    // This fork is pi-only: the handle always reports harness "pi"
    // and no detached job id.
    assert_eq!(s.harness, "pi");
    assert_eq!(s.job_id, None);
}
