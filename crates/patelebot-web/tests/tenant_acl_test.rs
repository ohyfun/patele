//! v0.8.18 档1 — per-user web isolation, end to end. A tenant token is gated
//! off user management + global IM credentials, while shared operational
//! surfaces stay available and project resources remain ownership-scoped.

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
async fn tenant_token_keeps_only_user_management() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    // A registered tenant — so its token resolves to a tenant identity.
    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let tenant_tok = tenant.web_token.clone();

    // An admin-owned project on disk (owner = the shared web-api pool). Written
    // directly (no scaffold → never touches the real ~/.claude.json).
    let admin_state = paths.project_state("adminproj");
    std::fs::create_dir_all(admin_state.parent().unwrap()).unwrap();
    let mut st = patelebot_core::ProjectState::initial_for_team("adminproj".into(), "dev".into());
    st.owner = Some("user:web-api".into());
    st.save(&admin_state).unwrap();

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();

    // Shared operational/library surfaces are available to every identity.
    for path in ["/api/v1/hosts", "/api/v1/skills"] {
        let r = c
            .get(format!("http://{addr}{path}"))
            .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "tenant reaches shared surface {path}");
    }

    // User management is admin-only.
    let r = c
        .post(format!("http://{addr}/api/v1/users"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .json(&serde_json::json!({"username": "bob", "password": "a-good-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "tenant can't create users");

    // `/api/v1/me` reflects the caller's identity (the SPA branches on it).
    let me_admin: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/me"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me_admin["is_admin"], serde_json::json!(true));

    let me_tenant: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/me"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me_tenant["is_admin"], serde_json::json!(false));
    assert_eq!(me_tenant["handle"], serde_json::json!("alice"));

    // `/auth/token` returns the CALLER's own wire token — NEVER the admin's (a
    // tenant getting the bootstrap token would be a privilege escalation).
    let tok: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/auth/token"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        tok["wire_token"],
        serde_json::json!(format!("patelebot:{tenant_tok}")),
        "tenant gets its OWN token",
    );
    assert_ne!(
        tok["wire_token"],
        serde_json::json!(format!("patelebot:{ADMIN_HEX}")),
        "must NOT leak the admin/bootstrap token",
    );

    // Projects: the tenant owns none → empty list (admin's projects don't leak).
    let projects: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/projects"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        projects.as_array().map(|a| a.len()),
        Some(0),
        "a tenant sees none of the admin's projects",
    );

    // The admin-owned project: the tenant 404s on EVERY project-scoped route —
    // the `project_acl_layer` middleware covers them all (detail, marketplace,
    // roles, …), not just the handlers with a per-handler gate.
    for path in [
        "/api/v1/projects/adminproj",
        "/api/v1/projects/adminproj/marketplace",
        "/api/v1/projects/adminproj/roles",
    ] {
        let r = c
            .get(format!("http://{addr}{path}"))
            .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "tenant must 404 on the admin's {path}");
    }
    // …including the destructive DELETE (a tenant can't drop the admin's project).
    let r = c
        .delete(format!("http://{addr}/api/v1/projects/adminproj"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "tenant can't DELETE the admin's project");

    // The admin reaches its own project's detail.
    let r = c
        .get(format!("http://{addr}/api/v1/projects/adminproj"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "admin sees its own project detail");
}

/// Regression: `can_see_project` must NOT wave the admin past the ACL for a
/// slug that was NEVER registered (a "ghost"). The orphan-deregister feature
/// loosened the admin branch to allow ANY state.json load failure, so
/// `/projects/<ghost>/sessions` reached the gateway (200-`[]` on GET, 500 on
/// POST) instead of 404. Now the admin is allowed only for a genuine ORPHAN
/// (registered in config.yaml, state.json gone) so it can still be deregistered.
#[tokio::test]
async fn admin_404s_on_ghost_slug_but_reaches_registered_orphan() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    // An ORPHAN: registered in config.yaml, but with NO .patelebot/state.json.
    patelebot_core::config::upsert_project(
        &paths.root,
        patelebot_core::config::ProjectEntry {
            slug: "orphanp".into(),
            path: tmp.path().join("orphanp"),
            host: patelebot_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();
    let admin = format!("Bearer patelebot:{ADMIN_HEX}");

    // Ghost (never registered) → 404 for the admin, NOT a gateway hit.
    let r = c
        .get(format!("http://{addr}/api/v1/projects/ghostxyz/sessions"))
        .header("Authorization", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        404,
        "admin must 404 on a never-registered ghost slug, not reach the gateway"
    );

    // Orphan (registered, state.json gone) → admin still gets past the ACL so a
    // broken registration remains cleanable (not 404).
    let r = c
        .get(format!("http://{addr}/api/v1/projects/orphanp/sessions"))
        .header("Authorization", &admin)
        .send()
        .await
        .unwrap();
    assert_ne!(
        r.status(),
        404,
        "admin must still reach a registered orphan to deregister it"
    );
}

/// The browser's SESSION (the current login) must win over a stale
/// `Authorization: Bearer` a script or an old client still sends. With accounts
/// the cookie carries an opaque session token, so the store — not the token
/// string — decides who the tab is.
#[tokio::test]
async fn session_cookie_beats_stale_bearer_header() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    // A real login for alice, minted before the server starts.
    let session = state.auth.sessions.create(&tenant.id);
    let addr = spawn(state).await;
    let c = client();

    // Fresh tenant session + a STALE admin Bearer: the session wins.
    let me: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/me"))
        .header("Cookie", format!("patelebot_session={session}"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        me["is_admin"],
        serde_json::json!(false),
        "the tenant's session must beat a stale admin Bearer",
    );
    assert_eq!(me["handle"], serde_json::json!("alice"));

    // Account endpoints act on the SESSION's account even when a stale bearer is
    // present: rotating issues the tenant's token, never the admin's.
    let tok: serde_json::Value = c
        .post(format!("http://{addr}/api/v1/auth/token"))
        .header("Cookie", format!("patelebot_session={session}"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let wire = tok["wire_token"].as_str().unwrap_or_default().to_string();
    assert!(
        wire.starts_with("patelebot:") && wire != format!("patelebot:{ADMIN_HEX}"),
        "the rotated token belongs to the session's account: {tok}",
    );

    // Fallback intact: a Bearer with NO cookie still resolves (scripts / CLI).
    let me_bearer: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/me"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        me_bearer["is_admin"],
        serde_json::json!(true),
        "Bearer remains the fallback when there is no cookie",
    );
}

#[tokio::test]
async fn project_acl_covers_legacy_action_pane_and_pty_routes() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let tenant_tok = tenant.web_token.clone();

    // An admin-owned project the tenant must not reach by ANY door.
    let state_path = paths.project_state("adminproj");
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let mut st = patelebot_core::ProjectState::initial_for_team("adminproj".into(), "dev".into());
    st.owner = Some("user:web-api".into());
    st.save(&state_path).unwrap();

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();

    for path in [
        "/api/adminproj/pane-snapshot.ansi",
        "/api/adminproj/s1/pane-snapshot.ansi",
        "/ws/adminproj/pty",
        "/ws/adminproj/s1/pty",
    ] {
        let r = c
            .get(format!("http://{addr}{path}"))
            .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "tenant must be gated off {path}");
    }
    for path in [
        "/api/adminproj/pause",
        "/api/adminproj/resume",
        "/api/adminproj/btw",
        "/api/adminproj/inject_decision",
        "/api/adminproj/s1/pause",
    ] {
        let r = c
            .post(format!("http://{addr}{path}"))
            .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
            .json(&serde_json::json!({"text": "x", "decision": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "tenant must be gated off {path}");
    }

    // The owner still reaches its own project's doors (the gate ran and
    // PASSED — these fail later, on the missing tmux/rmux pane, not at the ACL).
    let r = c
        .get(format!("http://{addr}/api/adminproj/pane-snapshot.ansi"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_ne!(
        r.status(),
        404,
        "the owner must still reach its own project's pane snapshot"
    );
}

/// The FLEET surface is owner-scoped, not "any logged-in user".
///
/// Cross-user fix (2026-07-30): the whole `hosts` route file ran with no
/// identity at all, so a plain tenant could read/mint the satellite join token
/// (a credential that attaches a MACHINE to this daemon and then runs agent
/// sessions on it), deregister the owner's satellites, drive the vendor-config
/// MCP write, and read the owner's entire project catalog — slugs and absolute
/// paths — off `GET /hosts/{host}` while `GET /api/v1/projects` correctly
/// showed them nothing. Same病根 as the 2026-07-28 sweep: handing the caller
/// something it was never authorized for.
#[tokio::test]
async fn fleet_surfaces_are_owner_scoped() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let tenant_tok = tenant.web_token.clone();

    // An admin-owned project, registered in the catalog AND on disk — what the
    // host page would list for `local`.
    let mut cfg = patelebot_core::config::PatelebotConfig::default();
    cfg.projects.push(patelebot_core::config::ProjectEntry {
        slug: "adminproj".into(),
        path: tmp.path().join("adminproj"),
        host: "local".into(),
        remote_slug: None,
        remote_path: None,
        team: "dev".into(),
        installed_at: chrono::Utc::now(),
    });
    patelebot_core::config::save(&paths.root, &cfg).unwrap();
    let admin_state = paths.project_state("adminproj");
    std::fs::create_dir_all(admin_state.parent().unwrap()).unwrap();
    let mut st = patelebot_core::ProjectState::initial_for_team("adminproj".into(), "dev".into());
    st.owner = Some("user:web-api".into());
    st.save(&admin_state).unwrap();

    let state = AppState::with_auth(paths, AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = client();

    // 1. Join tokens — reading one is as good as minting one: both owner-only.
    let r = c
        .get(format!("http://{addr}/api/v1/hosts/join-token"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "a tenant must not read the join token");
    let r = c
        .post(format!("http://{addr}/api/v1/hosts/join-token"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "a tenant must not mint a join token");

    // 2. Fleet membership.
    let r = c
        .delete(format!("http://{addr}/api/v1/hosts/dxa347"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "a tenant must not deregister a host");
    // 3. The host page's CATALOGED project list follows the SAME ownership
    //    policy as `GET /api/v1/projects` — which, for this tenant, is empty.
    //    (Un-cataloged satellite projects are a different thing: nobody owns
    //    one yet and `POST /projects/import` lets any identity claim it, so
    //    they stay visible — hiding them would break importing from the UI.)
    let detail: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/hosts/local"))
        .header("Authorization", format!("Bearer patelebot:{tenant_tok}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["projects"],
        serde_json::json!([]),
        "the host page must not leak the owner's catalog to a tenant",
    );

    // 4. The owner still sees its own fleet: token readable, catalog intact.
    let r = c
        .get(format!("http://{addr}/api/v1/hosts/join-token"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "the owner reads its own join token");
    let detail: serde_json::Value = c
        .get(format!("http://{addr}/api/v1/hosts/local"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["projects"][0]["slug"],
        serde_json::json!("adminproj"),
        "the owner still sees its own projects on the host page",
    );
}
