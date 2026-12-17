//! `GET /api/v1/usage` — the script-side read of per-harness ACCOUNT quota.
//!
//! The contract these lock:
//! - it lives inside the ordinary web-token gate (401 without one), not the
//!   admin gate: it is machine state, readable by any logged-in identity;
//! - a harness with an unexpired observation appears, one with none does NOT
//!   (no `unknown` row a reader could mistake for headroom), and a window whose
//!   own reset has passed is gone rather than presented as current;
//! - `?vendor=` narrows it, and an unknown token narrows it to nothing;
//! - the shape is the same one the MCP `status{detail:"usage"}` body publishes
//!   ([`patelebot_im::usage_view`]), because both render through it.
//!
//! No gateway is attached, which is deliberate: it proves the CACHED half
//! answers on its own — the numbers are the daemon's recorded observations,
//! not something a live session has to be around to supply.

use std::net::SocketAddr;

use patelebot_core::PatelebotPaths;
use patelebot_harness::{AccountUsage, ModelWindow};
use patelebot_web::{router_with_state, AppState, AuthState};
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelebotPaths {
    PatelebotPaths {
        root: root.join(".patelebot"),
        projects_root: root.join("projects"),
    }
}

async fn spawn(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// Seed the daemon's recorded observations. The usage route can only ever
/// report `pi` (its no-gateway read path iterates `AgentVendor::ALL`, which
/// is pi-only), so one pi entry carries every window kind: a live per-model
/// window AND one whose reset has already passed, proving live rows appear
/// and expired ones are dropped on read.
fn seed_observations(root: &std::path::Path) {
    let now = chrono::Utc::now();
    let iso = |hours: i64| (now + chrono::Duration::hours(hours)).to_rfc3339();
    patelebot_harness::usage_catalog::record_vendor_usage_in(
        root,
        "pi",
        "status card",
        &AccountUsage {
            subscription: Some("max".into()),
            five_hour_pct: Some(8),
            five_hour_resets_at: Some(iso(2)),
            weekly_pct: Some(23),
            weekly_resets_at: Some(iso(48)),
            weekly_severity: Some("warning".into()),
            credits_pct: Some(3),
            model_windows: vec![
                ModelWindow {
                    model: "Fable".into(),
                    pct: Some(16),
                    resets_at: Some(iso(48)),
                },
                // Expired on its own clock: the catalog must drop this row
                // while keeping the live per-model window above.
                ModelWindow {
                    model: "Muse".into(),
                    pct: Some(30),
                    resets_at: Some(iso(-24)),
                },
            ],
        },
    )
    .unwrap();
}

#[tokio::test]
async fn usage_is_inside_the_web_token_gate() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;

    let denied = client()
        .get(format!("http://{addr}/api/v1/usage"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401, "no token ⇒ 401");

    // Any authenticated identity reads it — no admin gate (contrast
    // `/api/v1/vendors/quota`, which probes vendor APIs with credentials).
    let allowed = client()
        .get(format!("http://{addr}/api/v1/usage"))
        .header("Authorization", format!("Bearer patelebot:{TOKEN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    assert!(allowed.json::<Value>().await.unwrap()["usage"].is_object());
}

#[tokio::test]
async fn usage_reports_the_observed_harness_and_drops_expired_windows() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    seed_observations(&paths.root);
    let addr = spawn(AppState::new(paths)).await;

    let body: Value = client()
        .get(format!("http://{addr}/api/v1/usage"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let usage = body["usage"].as_object().expect("a usage map");
    // WHY only "pi": the no-gateway read path iterates AgentVendor::ALL,
    // which is pi-only, so the observed-harness set is at most {pi}.
    assert_eq!(
        usage.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["pi"],
        "observed harness only, and all of it: {body}"
    );

    assert_eq!(usage["pi"]["subscription"], "max");
    assert_eq!(usage["pi"]["source"], "status card");
    assert!(usage["pi"]["observed"].is_string());
    let windows = usage["pi"]["windows"].as_array().unwrap();
    assert_eq!(windows[0]["w"], "5h");
    assert_eq!(windows[0]["pct"], 8);
    assert_eq!(windows[1]["w"], "7d");
    assert_eq!(windows[1]["severity"], "warning");
    // A per-model window is a weekly row PLUS the harness's own model name.
    assert_eq!(windows[2]["w"], "7d");
    assert_eq!(windows[2]["model"], "Fable");
    assert_eq!(windows[2]["pct"], 16);
    assert_eq!(windows[3]["w"], "credits");
    // The expired per-model window's own reset has passed: the catalog drops
    // it on read, so four rows above and never five, and the stale row is
    // never presented as current.
    assert_eq!(windows.len(), 4, "{body}");
    assert!(
        !windows.iter().any(|w| w["model"] == "Muse"),
        "the expired per-model window must be dropped, not shown stale: {body}"
    );
}

#[tokio::test]
async fn the_vendor_filter_narrows_to_pi_and_an_unknown_token_to_none() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    seed_observations(&paths.root);
    let addr = spawn(AppState::new(paths)).await;

    let one: Value = client()
        .get(format!("http://{addr}/api/v1/usage?vendor=pi"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        one["usage"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["pi"]
    );

    // An unknown token is not an error: it matches nothing, so the answer is
    // an empty map - a typo must never widen it to every harness.
    let typo: Value = client()
        .get(format!("http://{addr}/api/v1/usage?vendor=not-a-harness"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        typo["usage"].as_object().unwrap().len(),
        0,
        "an unknown token must not widen the answer: {typo}"
    );

    // WHY a second, unseeded server: the filter's other empty path is a REAL
    // token whose harness has no observation on disk. It must answer empty
    // too - and above all must not fall back to "everything".
    let blank = TempDir::new().unwrap();
    let blank_addr = spawn(AppState::new(fake_paths(blank.path()))).await;
    let unobserved: Value = client()
        .get(format!("http://{blank_addr}/api/v1/usage?vendor=pi"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        unobserved["usage"].as_object().unwrap().len(),
        0,
        "a real token with nothing observed must not widen the answer: {unobserved}"
    );
}

/// An install nobody has run yet answers with an empty map, not an error —
/// a caller can branch on "no harness observed" without special-casing a 500.
#[tokio::test]
async fn an_empty_install_is_an_empty_map() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn(AppState::new(fake_paths(tmp.path()))).await;
    let resp = client()
        .get(format!("http://{addr}/api/v1/usage"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["usage"].as_object().unwrap().len(), 0);
}
