//! Per-user workspace directories and project-creation rules (web API).

use std::net::SocketAddr;

use patelebot_core::tenants::TenantRegistry;
use patelebot_core::PatelebotPaths;
use patelebot_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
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

fn bearer(hex: &str) -> String {
    format!("Bearer patelebot:{hex}")
}

#[tokio::test]
async fn new_user_gets_default_workspace_and_can_only_create_one_folder_under_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let workspace_root = paths.root.join("workspace");
    let state = AppState::with_auth(paths.clone(), AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}");

    // Invalid usernames are rejected before anything is created.
    for bad in [
        "default",
        "Default",
        "1alice",
        "alice_bob",
        "alice-bob",
        "alice.bob",
        "",
    ] {
        let r = c
            .post(format!("{base}/api/v1/users"))
            .header("Authorization", bearer(ADMIN_HEX))
            .json(&json!({"username": bad, "password": "a-good-secret"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "username {bad:?} must be rejected");
    }
    assert!(
        !workspace_root.exists(),
        "rejected usernames create no workspace"
    );

    // Creating alice creates workspace/alice/default and registers it as the
    // default project owned by alice.
    let created: Value = c
        .post(format!("{base}/api/v1/users"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"username": "Alice2", "password": "a-good-secret", "role": "member"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["username"], "Alice2");
    let default_dir = workspace_root.join("Alice2").join("default");
    assert!(
        default_dir.is_dir(),
        "default workspace must exist at {}",
        default_dir.display()
    );
    let cfg = patelebot_core::config::load(&paths.root).unwrap();
    let default_project = cfg
        .projects
        .iter()
        .find(|p| p.path == default_dir)
        .expect("default workspace must be a registered project");
    assert_eq!(default_project.slug, "alice2-default");

    let reg = TenantRegistry::load(&paths.users_dir());
    let alice = reg.by_handle("Alice2").expect("registered tenant");
    let token = alice.web_token.clone();

    // Tenant sees its own default workspace.
    let list: Value = c
        .get(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let slugs: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["slug"].as_str())
        .collect();
    assert_eq!(slugs, vec!["alice2-default"]);

    // A member's "path" is a single folder name under their own directory.
    let created_ws: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(&token))
        .json(&json!({"slug": "notes", "path": "notes"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let notes = workspace_root.join("Alice2").join("notes");
    assert_eq!(created_ws["path"], notes.display().to_string());
    assert!(notes.join(".patelebot/state.json").is_file());

    // System paths, parent traversal and nested paths are refused for members.
    for bad in ["/etc/passwd", "../escape", "a/b", "~/work/x", ".."] {
        let r = c
            .post(format!("{base}/api/v1/projects"))
            .header("Authorization", bearer(&token))
            .json(&json!({"slug": "evil", "path": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "member path {bad:?} must be rejected");
    }

    // The local admin may still enter an absolute system directory.
    let sys_dir = tmp.path().join("system-dir");
    let admin_created: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"slug": "sysdir", "path": sys_dir.display().to_string()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(admin_created["path"], sys_dir.display().to_string());
    assert!(sys_dir.join(".patelebot/state.json").is_file());

    // Admin system paths must start with `/` (no `~` or relative paths).
    for bad in ["~/system-dir", "relative/dir", "/"] {
        let r = c
            .post(format!("{base}/api/v1/projects"))
            .header("Authorization", bearer(ADMIN_HEX))
            .json(&json!({"slug": "badadmin", "path": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "admin path {bad:?} must be rejected");
    }
}
