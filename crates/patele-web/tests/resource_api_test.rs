//! v0.8.6 W5b ResDisk — resource API route integration tests.
//!
//! Each case fixtures a project under a tempdir-backed `PatelePaths`,
//! spins a real axum listener (so the full `stateful_router` — including
//! the api_v1 GETs sharing paths with the new POST/DELETE — builds
//! without a route collision), fires the relevant request, and asserts
//! the status + body shape + disk side effect.
//!
//! These cover the disk/config-backed verbs only (the gateway is left
//! `None`, the standalone "internal web" path); the session endpoints +
//! their gateway-stop behaviour land in the next stage's smoke tests.
//! Auth is disabled (loopback default) so these focus on route logic.

use std::net::SocketAddr;

use patele_core::{disable_tool_surface_bootstrap_for_tests, PatelePaths};
use patele_web::{router_with_state, AppState};
use tempfile::TempDir;
use tokio::net::TcpListener;

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
        projects_root: root.join("projects"),
    }
}

async fn spawn(state: AppState) -> SocketAddr {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost,::1");
    std::env::set_var("no_proxy", "127.0.0.1,localhost,::1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

// --------------------------- capabilities ---------------------------

#[tokio::test]
async fn get_capabilities_lists_both_pi_backends() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let addr = spawn(AppState::new(paths)).await;
    let resp = reqwest::get(format!("http://{addr}/api/v1/capabilities"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    let harnesses = v.get("harnesses").unwrap().as_array().unwrap();
    // Two Pi-compatible backends, preferred default (pi-bolt) first;
    // availability is PATH-probe dynamic.
    assert_eq!(
        harnesses.len(),
        2,
        "expected 2 harnesses (pi-bolt + pi), got {}",
        harnesses.len()
    );
    let ids: Vec<&str> = harnesses
        .iter()
        .map(|h| h.get("id").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(ids, ["pi-bolt", "pi"]);
    // `available` is a bool; `providers` is an array (empty for now).
    for h in harnesses {
        assert!(h.get("available").unwrap().is_boolean());
        assert!(h.get("providers").unwrap().as_array().unwrap().is_empty());
        assert!(h.get("tool_surface").unwrap().is_string());
        assert!(h.get("vendor").unwrap().is_string());
    }
    for vendor in ["pi-bolt", "pi"] {
        let row = harnesses.iter().find(|e| e["vendor"] == vendor).unwrap();
        assert_eq!(row["tool_surface"], "managed_session_bridge");
        let expected = patele_core::host_registry::AgentProbeSpec::by_vendor(vendor)
            .and_then(patele_core::host_registry::AgentProbeSpec::tool_surface_notice)
            .unwrap();
        assert_eq!(row["tool_surface_note"], expected);
    }
}

// ------------------------------ models ------------------------------

/// `GET /api/v1/models` is the affordance side of `POST .../sessions`
/// accepting `model` + `effort`. Two properties matter to a client building
/// a spawn composer: an OBSERVED vendor reports its own ids with dated
/// provenance, and an UNOBSERVED vendor still gets a row — otherwise the
/// picker silently loses vendors that simply have not run yet.
#[tokio::test]
async fn get_models_reports_pi_with_observed_and_fallback_rows() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let root = paths.root.clone();
    let addr = spawn(AppState::new(paths)).await;

    // Two Pi-compatible backends — one row each, preferred default first.
    let resp = reqwest::get(format!("http://{addr}/api/v1/models"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    let vendors = v["vendors"].as_array().expect("vendors array");
    let names: Vec<&str> = vendors
        .iter()
        .map(|e| e["vendor"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["pi-bolt", "pi"]);

    // Never observed: an honest empty model list + null provenance. Pi has
    // no pinned effort ladder, so the ladder is empty too — never invented.
    let pi = vendors.iter().find(|e| e["vendor"] == "pi").unwrap();
    assert_eq!(pi["models"], serde_json::json!([]));
    assert!(pi["observed_at"].is_null(), "{pi}");
    assert!(pi["source"].is_null(), "{pi}");
    assert_eq!(pi["efforts"], serde_json::json!([]));

    // Observed: pi's own handshake ids with dated provenance, and the
    // vendor-level ladder is the union its models declared.
    patele_core::model_catalog::record_vendor_models_in(
        &root,
        "pi",
        "ACP session availableModels",
        vec![patele_core::model_catalog::CatalogModel {
            id: "pi-code/k3".to_string(),
            display_name: Some("K3".to_string()),
            efforts: vec!["low".to_string(), "high".to_string(), "max".to_string()],
        }],
    )
    .unwrap();

    let resp = reqwest::get(format!("http://{addr}/api/v1/models"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    let vendors = v["vendors"].as_array().expect("vendors array");
    let pi = vendors.iter().find(|e| e["vendor"] == "pi").unwrap();
    assert_eq!(pi["source"], "ACP session availableModels");
    assert!(
        pi["observed_at"].as_str().unwrap().starts_with("20"),
        "observed row carries an RFC3339 capture time: {pi}"
    );
    assert_eq!(pi["models"][0]["id"], "pi-code/k3");
    assert_eq!(pi["models"][0]["display_name"], "K3");
    assert_eq!(
        pi["models"][0]["efforts"],
        serde_json::json!(["low", "high", "max"])
    );
    assert_eq!(
        pi["efforts"],
        serde_json::json!(["low", "high", "max"]),
        "vendor-level ladder is the union its own handshake declared"
    );
}

// ----------------------------- projects -----------------------------

#[tokio::test]
async fn post_project_creates_and_registers() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let root = paths.root.clone();
    let target = tmp.path().join("adopted-repo");
    let addr = spawn(AppState::new(paths)).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({
            "slug": "myapp",
            "path": target.display().to_string(),
            "team": "dev",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v.get("slug").unwrap(), "myapp");
    assert_eq!(v.get("host").unwrap(), "local");
    assert_eq!(v.get("path").unwrap(), &target.display().to_string());

    // Side effects: state.json on disk + registered in config.yaml.
    assert!(target.join(".patele/state.json").exists());
    assert!(target.join("AGENTS.md").is_file());
    assert!(target.join(".gitignore").is_file());
    assert!(!target.join("CLAUDE.md").exists());
    assert!(!target.join(".patele/workflow.yaml").exists());
    let entry = patele_core::lookup_project_in_config(&root, "myapp")
        .unwrap()
        .expect("myapp registered");
    assert_eq!(entry.path, target);
    assert_eq!(entry.host, "local");
    assert_eq!(entry.team, "dev");
}

#[tokio::test]
async fn post_project_rejects_bad_slug() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let addr = spawn(AppState::new(paths)).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({ "slug": "Bad Slug", "path": "/tmp/x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn post_project_refresh_preserves_team_unless_explicit() {
    disable_tool_surface_bootstrap_for_tests();
    for (team, expected) in [(None, "ops"), (Some("design"), "design")] {
        let tmp = TempDir::new().unwrap();
        let paths = fake_paths(tmp.path());
        let root = paths.root.clone();
        let target = tmp.path().join("existing-repo");
        let state_path = PatelePaths::project_state_in(&target);
        patele_core::ProjectState::initial_for_team("old".into(), "ops".into())
            .save(&state_path)
            .unwrap();
        let addr = spawn(AppState::new(paths)).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/v1/projects"))
            .json(&serde_json::json!({
                "slug": "adopted", "path": target, "team": team,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let state = patele_core::ProjectState::load(&state_path).unwrap();
        assert_eq!(state.team, expected);
        assert_eq!(state.owner.as_deref(), Some("user:web-api"));
        assert_eq!(
            patele_core::lookup_project_in_config(&root, "adopted")
                .unwrap()
                .unwrap()
                .team,
            expected
        );
    }
}

#[tokio::test]
async fn post_project_rejects_relative_path() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let addr = spawn(AppState::new(paths)).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({ "slug": "myapp", "path": "rel/dir" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn post_project_auto_appends_on_duplicate_slug() {
    // A duplicate slug does NOT 409 — `handle_create_project` AUTO-APPENDS a
    // numeric suffix (dup → dup2), the same rule `patele init` uses (red line:
    // "新建项目 slug = 目录名 + 数字累加"). The 201 body carries the slug actually
    // used. The collision is between two DIFFERENT directories: the same
    // directory again is the same project (#239, see
    // `post_projects_on_a_registered_directory_returns_that_project`).
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let target = tmp.path().join("repo1");
    let other = tmp.path().join("elsewhere").join("repo1");
    let addr = spawn(AppState::new(paths)).await;
    let client = reqwest::Client::new();

    let first = client
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({ "slug": "dup", "path": target.display().to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 201);

    let second = client
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({ "slug": "dup", "path": other.display().to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 201);
    let created: serde_json::Value = second.json().await.unwrap();
    assert_eq!(
        created["slug"], "dup2",
        "duplicate slug auto-appends: {created}"
    );
}

#[tokio::test]
async fn delete_project_deregisters_without_gateway() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let root = paths.root.clone();
    let target = tmp.path().join("torm");
    let addr = spawn(AppState::new(paths)).await;
    let client = reqwest::Client::new();

    // Create then delete.
    client
        .post(format!("http://{addr}/api/v1/projects"))
        .json(&serde_json::json!({ "slug": "torm", "path": target.display().to_string() }))
        .send()
        .await
        .unwrap();

    let resp = client
        .delete(format!("http://{addr}/api/v1/projects/torm"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v.get("removed").unwrap(), true);
    // sessions_stopped is empty (no gateway attached).
    assert!(v
        .get("sessions_stopped")
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());

    // Deregistered from config.yaml; working tree NOT purged.
    assert!(patele_core::lookup_project_in_config(&root, "torm")
        .unwrap()
        .is_none());
    assert!(
        target.exists(),
        "DELETE must NOT file-purge the working tree"
    );
    assert!(target.join(".patele/state.json").exists());
}

#[tokio::test]
async fn delete_unknown_project_404() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let addr = spawn(AppState::new(paths)).await;
    let resp = reqwest::Client::new()
        .delete(format!("http://{addr}/api/v1/projects/ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}
