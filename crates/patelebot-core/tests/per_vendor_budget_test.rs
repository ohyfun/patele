//! Budget-cap tests for the pi-only cost pipeline:
//! `queries::compute_cost_summary` rolls 24h cost into the aggregate and
//! the per-vendor map, and the orchestrator's `enforce_budget` reads
//! `budgets_v060.pi.max_cost_usd_per_24h`.
//!
//! These tests exercise the pure-event-slice helper directly (no
//! orchestrator) so they stay deterministic + hermetic.

use chrono::Utc;
use patelebot_core::queries::compute_cost_summary;
use serde_json::json;

fn done_event(vendor: Option<&str>, cost: f64, sid: &str) -> serde_json::Value {
    let ts = Utc::now().to_rfc3339();
    let mut e = json!({
        "event": "agent_done",
        "role": "coder",
        "session_id": sid,
        "status": "completed",
        "cost_usd": cost,
        "slug": "demo",
        "ts": ts,
    });
    if let Some(v) = vendor {
        e["vendor"] = serde_json::Value::String(v.to_string());
    }
    e
}

fn terminal_probe(_: Option<&str>) -> patelebot_core::job_liveness::JobLiveness {
    patelebot_core::job_liveness::JobLiveness::Terminal {
        status: "completed",
        cost_usd: 0.0,
    }
}

#[test]
fn cost_summary_splits_per_vendor_when_field_present() {
    let events = vec![
        done_event(Some("pi"), 1.25, "s1"),
        done_event(Some("pi"), 0.75, "s3"),
    ];
    let summary = compute_cost_summary(&events, Utc::now(), terminal_probe);
    assert!((summary.cost_24h_usd - 2.0).abs() < 1e-9);
    assert_eq!(
        summary.cost_24h_by_vendor.get("pi").copied(),
        Some(2.0),
        "{:?}",
        summary.cost_24h_by_vendor
    );
}

#[test]
fn cost_summary_skips_vendor_split_when_field_missing() {
    // Legacy events lacked the vendor field. They contribute to the
    // aggregate but the per-vendor map stays empty.
    let events = vec![done_event(None, 5.0, "s1"), done_event(None, 1.0, "s2")];
    let summary = compute_cost_summary(&events, Utc::now(), terminal_probe);
    assert!((summary.cost_24h_usd - 6.0).abs() < 1e-9);
    assert!(summary.cost_24h_by_vendor.is_empty());
}

#[test]
fn cost_summary_aggregates_total_per_vendor() {
    let events = vec![
        done_event(Some("pi"), 10.0, "s1"),
        done_event(Some("pi"), 2.0, "s3"),
        done_event(Some("pi"), 4.0, "s4"),
    ];
    let summary = compute_cost_summary(&events, Utc::now(), terminal_probe);
    assert_eq!(summary.cost_total_by_vendor.get("pi").copied(), Some(16.0));
    assert!((summary.cost_total_usd - 16.0).abs() < 1e-9);
}

#[test]
fn cost_summary_per_vendor_serialises_in_json() {
    // JSON shape contract: cost_24h_by_vendor + cost_total_by_vendor
    // must be present (default-empty) for SPA / API consumers.
    let summary = compute_cost_summary(&[], Utc::now(), terminal_probe);
    let j = serde_json::to_value(&summary).unwrap();
    assert!(j.get("cost_24h_by_vendor").is_some());
    assert!(j.get("cost_total_by_vendor").is_some());
    assert!(j["cost_24h_by_vendor"].is_object());
}

#[test]
fn budgets_aggregated_cap_uses_patelebot_cost_helper() {
    use patelebot_cost::{BudgetCap, Budgets};
    let b = Budgets {
        pi: BudgetCap {
            max_cost_usd_per_24h: Some(7.0),
            ..Default::default()
        },
    };
    assert_eq!(b.aggregated_cost_cap_24h(), Some(7.0));
}
