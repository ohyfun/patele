//! v0.9.0 W3 (G9) — `patelebot_core::host_registry::probe_agents` env-mutating
//! coverage. Isolated integration test (own process) per CLAUDE.md §六:
//! `set_var`/`remove_var` on shared `PATELEBOT_*_BIN` keys never belongs in a
//! lib `#[cfg(test)] mod tests` that shares a process with unrelated tests.
//!
//! This fork drives **pi only**, so the probe surface is exactly one vendor.

use patelebot_core::host_registry::{probe_agents, AGENT_PROBE_SPECS};

#[test]
fn probe_agents_covers_pi_only_and_folds_missing_binary() {
    let temp = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", temp.path().join("home"));
    std::env::set_var("PATELEBOT_HOME", temp.path().join("patelebot-home"));
    for spec in AGENT_PROBE_SPECS {
        std::env::set_var(spec.bin_env, "/nonexistent/patelebot-fake-zzz");
    }
    let agents = probe_agents();
    assert_eq!(agents.len(), 1);
    assert!(agents
        .iter()
        .all(|a| !a.installed && a.status == "not_installed" && a.version.is_none()));
    for spec in AGENT_PROBE_SPECS {
        std::env::remove_var(spec.bin_env);
    }
    std::env::remove_var("HOME");
    std::env::remove_var("PATELEBOT_HOME");
}
