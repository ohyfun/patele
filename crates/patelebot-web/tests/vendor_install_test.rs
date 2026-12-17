//! VENDOR-INSTALL-1 — the admin one-click vendor install/update job surface:
//! `POST /api/v1/hosts/{host}/vendors/{vendor}/install` and `GET
//! .../install/{job_id}` (poll).
//!
//! This fork drives **pi only**, and pi carries no one-click install recipe —
//! so every install POST is honestly rejected here. These tests pin the
//! rejection contract (auth gate, host gate, vendor gate, recipe gate). The
//! job machinery itself (npm argv execution, output tail, same-vendor dedup)
//! stays generic for a future recipe-bearing vendor and is unit-covered in
//! `routes::vendor_install::tests`.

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

fn admin_auth() -> String {
    format!("Bearer patelebot:{ADMIN_HEX}")
}

#[tokio::test]
async fn tenant_is_403_on_install_and_poll() {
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
    let c = client();

    let r = c
        .post(format!(
            "http://{addr}/api/v1/hosts/local/vendors/pi/install"
        ))
        .header("Authorization", &tauth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "tenant must not start an install job");

    let r = c
        .get(format!(
            "http://{addr}/api/v1/hosts/local/vendors/pi/install/job-zzz"
        ))
        .header("Authorization", &tauth)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "tenant must not poll an install job");
}

#[tokio::test]
async fn unknown_host_vendor_and_recipe_less_vendor_are_rejected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();

    // A satellite host: installs are local-only.
    let r = c
        .post(format!(
            "http://{addr}/api/v1/hosts/sat-1/vendors/pi/install"
        ))
        .header("Authorization", admin_auth())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Unknown vendor token.
    let r = c
        .post(format!(
            "http://{addr}/api/v1/hosts/local/vendors/gemini/install"
        ))
        .header("Authorization", admin_auth())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // pi has no one-click recipe in this fork: 400, and the error points at
    // the manual install docs link.
    let r = c
        .post(format!(
            "http://{addr}/api/v1/hosts/local/vendors/pi/install"
        ))
        .header("Authorization", admin_auth())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: serde_json::Value = r.json().await.unwrap();
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("manually"), "{error}");
    assert!(error.contains("pi.dev"), "{error}");

    // The poll endpoint gates on the same vendor validation, so for a
    // recipe-less vendor it answers 400 before any job lookup — a pi-only
    // fork can never reach the "unknown job id → 404" branch.
    let r = c
        .get(format!(
            "http://{addr}/api/v1/hosts/local/vendors/pi/install/nope"
        ))
        .header("Authorization", admin_auth())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}
