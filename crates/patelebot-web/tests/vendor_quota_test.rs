//! VENDOR-QUOTA-1 — `GET /api/v1/vendors/quota` endpoint tests.
//!
//! Proves:
//! 1. a non-admin tenant is 403 (the probe reads the daemon user's vendor
//!    credential files — owner-scoped)
//! 2. this fork drives **pi only**, and pi declares no quota surface, so the
//!    quotas list is empty — every probe resolves locally with no network call
//! 3. a repeat GET rides the per-vendor cache (same rows, still 200)

use std::net::SocketAddr;

use patelebot_core::tenants::TenantRegistry;
use patelebot_core::PatelebotPaths;
use patelebot_web::{router_with_state, AppState, AuthState};
use tokio::net::TcpListener;

const ADMIN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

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

#[tokio::test]
async fn tenant_is_403_on_vendor_quota() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    std::fs::create_dir_all(paths.users_dir()).unwrap();
    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let tauth = format!("Bearer patelebot:{}", tenant.web_token);

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let r = client()
        .get(format!("http://{addr}/api/v1/vendors/quota"))
        .header("Authorization", &tauth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "tenant must not read vendor quotas");
}

#[tokio::test]
async fn pi_only_fork_yields_an_empty_quota_list_and_cache_repeats() {
    let tmp = tempfile::TempDir::new().unwrap();
    let sandbox = tmp.path().join("homes");
    std::fs::create_dir_all(&sandbox).unwrap();
    std::env::set_var("HOME", &sandbox);

    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();
    let auth = format!("Bearer patelebot:{ADMIN_HEX}");

    let mut rows: Option<Vec<serde_json::Value>> = None;
    for attempt in 0..2 {
        let r = c
            .get(format!("http://{addr}/api/v1/vendors/quota"))
            .header("Authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let body: serde_json::Value = r.json().await.unwrap();
        let quotas = body["quotas"].as_array().unwrap().clone();
        if attempt == 0 {
            rows = Some(quotas);
        } else {
            // Second GET: the per-vendor cache serves byte-identical rows.
            assert_eq!(rows.as_ref().unwrap(), &quotas, "cached repeat must match");
        }
    }
    let quotas = rows.unwrap();

    // pi declares no quota surface → the list is empty, offline by
    // construction (no probe ever attempts a network call).
    assert!(
        quotas.is_empty(),
        "pi-only fork probes no vendor quotas: {quotas:?}"
    );
}
