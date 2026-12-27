//! Per-user workspace directories and project-creation rules (web API).

use std::net::SocketAddr;

use patele_core::tenants::TenantRegistry;
use patele_core::PatelePaths;
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const ADMIN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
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
    format!("Bearer patele:{hex}")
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
    let cfg = patele_core::config::load(&paths.root).unwrap();
    let default_project = cfg
        .projects
        .iter()
        .find(|p| p.path == default_dir)
        .expect("default workspace must be a registered project");
    assert_eq!(default_project.slug, "default");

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
    assert_eq!(slugs, vec!["default"]);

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
    assert!(notes.join(".patele/state.json").is_file());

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
    assert!(sys_dir.join(".patele/state.json").is_file());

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

#[tokio::test]
async fn workspace_isolation_and_admin_external_metadata_survive_restart() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let workspace_root = paths.root.join("workspace");
    let state = AppState::with_auth(paths.clone(), AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}");

    // Two regular users.
    for name in ["alice", "bob"] {
        c.post(format!("{base}/api/v1/users"))
            .header("Authorization", bearer(ADMIN_HEX))
            .json(&json!({"username": name, "password": "a-good-secret"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let reg = TenantRegistry::load(&paths.users_dir());
    let alice = reg.by_handle("alice").unwrap();
    let bob = reg.by_handle("bob").unwrap();
    let alice_tok = alice.web_token.clone();
    let bob_tok = bob.web_token.clone();
    let alice_id = alice.id.clone();
    let bob_id = bob.id.clone();

    // Bob creates a workspace; it lands under workspace/bob/secret.
    let bob_ws: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(&bob_tok))
        .json(&json!({"slug": "secret", "path": "secret"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let secret_dir = workspace_root.join("bob").join("secret");
    assert_eq!(bob_ws["path"], secret_dir.display().to_string());

    // Alice cannot list, inspect, browse or start a session in Bob's workspace.
    let alice_list: Value = c
        .get(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(&alice_tok))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alice_slugs: Vec<&str> = alice_list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["slug"].as_str())
        .collect();
    assert!(!alice_slugs.contains(&"secret"), "alice list: {alice_list}");
    for path in ["/api/v1/projects/secret", "/api/v1/projects/secret/files"] {
        let r = c
            .get(format!("{base}{path}"))
            .header("Authorization", bearer(&alice_tok))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "alice must be denied {path}");
    }
    let r = c
        .post(format!("{base}/api/v1/projects/secret/sessions"))
        .header("Authorization", bearer(&alice_tok))
        .json(&json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        404,
        "alice must not create a session in Bob's workspace"
    );

    // Even tampered ownership metadata cannot escape the username boundary:
    // 1) Alice-owned project physically inside Bob's workspace -> denied.
    let stolen_dir = workspace_root.join("bob").join("stolen");
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "stolen",
            dir: &stolen_dir,
            team: Some("dev"),
            owner: Some(&format!("user:{alice_id}")),
        },
    )
    .unwrap();
    // 2) Alice-owned project outside her workspace root -> denied.
    let outside_dir = tmp.path().join("outside-alice");
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "outside",
            dir: &outside_dir,
            team: Some("dev"),
            owner: Some(&format!("user:{alice_id}")),
        },
    )
    .unwrap();
    for slug in ["stolen", "outside"] {
        let r = c
            .get(format!("{base}/api/v1/projects/{slug}"))
            .header("Authorization", bearer(&alice_tok))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            404,
            "{slug} must be outside Alice's allowed root"
        );
    }
    // And an owner-mismatched project in Alice's own directory is still denied.
    let planted_dir = workspace_root.join("alice").join("planted");
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "planted",
            dir: &planted_dir,
            team: Some("dev"),
            owner: Some(&format!("user:{bob_id}")),
        },
    )
    .unwrap();
    let r = c
        .get(format!("{base}/api/v1/projects/planted"))
        .header("Authorization", bearer(&alice_tok))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "owner mismatch must stay denied");

    // Admin adds an external workspace outside the per-user workspace root.
    let external_dir = tmp.path().join("srv").join("extra");
    let created: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"slug": "extra", "path": external_dir.display().to_string()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["path"], external_dir.display().to_string());

    // Metadata is recorded in both the catalog and the workspace state.
    let cfg = patele_core::config::load(&paths.root).unwrap();
    assert_eq!(
        cfg.projects
            .iter()
            .find(|p| p.slug == "extra")
            .unwrap()
            .path,
        external_dir
    );
    let ext_state =
        patele_core::ProjectState::load(&patele_core::PatelePaths::project_state_in(&external_dir))
            .unwrap();
    assert_eq!(ext_state.owner.as_deref(), Some("user:web-api"));
    assert!(ext_state.workspace_external);

    // Tenants never see or reach the admin's external workspace.
    let alice_list: Value = c
        .get(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(&alice_tok))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!alice_list
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["slug"] == "extra"));
    let r = c
        .get(format!("{base}/api/v1/projects/extra"))
        .header("Authorization", bearer(&alice_tok))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Simulate a daemon restart: a fresh AppState reads the same metadata from
    // disk and still exposes the admin's external workspace.
    let restarted = AppState::with_auth(paths.clone(), AuthState::enabled(ADMIN_HEX.into()));
    let addr2 = spawn(restarted).await;
    let base2 = format!("http://{addr2}");
    let admin_list: Value = c
        .get(format!("{base2}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let extra = admin_list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["slug"] == "extra")
        .expect("admin external workspace must reload after restart");
    assert_eq!(extra["path"], external_dir.display().to_string());
    let detail = c
        .get(format!("{base2}/api/v1/projects/extra"))
        .header("Authorization", bearer(ADMIN_HEX))
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), 200);
    let r = c
        .get(format!("{base2}/api/v1/projects/extra"))
        .header("Authorization", bearer(&alice_tok))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "isolation holds after restart");
}

/// Creating or re-registering a workspace must never move, restamp or delete an
/// existing one: every earlier workspace stays registered, keeps its owner and
/// keeps its files byte-for-byte. This is the "丢工作区" regression guard.
#[tokio::test]
async fn creating_a_workspace_leaves_existing_workspaces_intact() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let workspace_root = paths.root.join("workspace");
    let state = AppState::with_auth(paths.clone(), AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}");

    let created: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"slug": "first", "path": "first"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_dir = workspace_root.join("admin").join("first");
    assert_eq!(created["path"], first_dir.display().to_string());
    let first_state_path = first_dir.join(".patele/state.json");
    let first_state_before = std::fs::read(&first_state_path).unwrap();
    // User data + chat history living in the first workspace.
    std::fs::write(first_dir.join("notes.txt"), "keep me").unwrap();
    std::fs::create_dir_all(first_dir.join(".patele/chat/s1")).unwrap();
    std::fs::write(first_dir.join(".patele/chat/s1/turns.jsonl"), "{}\n").unwrap();

    // A second workspace.
    let second: Value = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"slug": "second", "path": "second"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        second["path"],
        workspace_root
            .join("admin")
            .join("second")
            .display()
            .to_string()
    );

    // Both are still listed.
    let list: Value = c
        .get(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut slugs: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["slug"].as_str())
        .collect();
    slugs.sort();
    assert_eq!(slugs, vec!["first", "second"], "list: {list}");

    // The first workspace is untouched, byte for byte.
    assert_eq!(
        std::fs::read(&first_state_path).unwrap(),
        first_state_before,
        "creating a second workspace must not rewrite the first's state.json"
    );
    assert_eq!(
        std::fs::read_to_string(first_dir.join("notes.txt")).unwrap(),
        "keep me"
    );
    assert_eq!(
        std::fs::read_to_string(first_dir.join(".patele/chat/s1/turns.jsonl")).unwrap(),
        "{}\n"
    );

    // Re-registering the SAME directory under another slug resolves to the
    // existing project (200) and leaves its state alone.
    let dup = c
        .post(format!("{base}/api/v1/projects"))
        .header("Authorization", bearer(ADMIN_HEX))
        .json(&json!({"slug": "first-copy", "path": "first"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 200, "same directory resolves to its project");
    let dup_body: Value = dup.json().await.unwrap();
    assert_eq!(dup_body["slug"], "first");
    assert_eq!(
        std::fs::read(&first_state_path).unwrap(),
        first_state_before,
        "re-registering the same directory must not restamp state.json"
    );
    let cfg = patele_core::config::load(&paths.root).unwrap();
    assert_eq!(
        cfg.projects.len(),
        2,
        "no duplicate entry may be added for the same directory: {:?}",
        cfg.projects
    );
}
