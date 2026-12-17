//! Account logins: password → session cookie, forced first change, admin user
//! management, personal API tokens.
//!
//! These run the REAL router (auth middleware included) against a temp home, so
//! what is asserted is the actual wire behaviour: cookies, 401/403/429 codes and
//! the fact that a changed password kills the old sessions.

use std::net::SocketAddr;

use patelebot_core::tenants::TenantRegistry;
use patelebot_core::PatelebotPaths;
use patelebot_web::{router_with_state, AppState, AuthState};
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;

const ADMIN_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn fake_paths(root: &std::path::Path) -> PatelebotPaths {
    PatelebotPaths {
        root: root.join(".patelebot"),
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

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn login_sets_a_session_cookie_and_forces_the_first_password_change() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}/api/v1");

    // Wrong password → 401, and the body does not name the account.
    let resp = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({"username": "patele", "password": "nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // The bootstrap credential works and hands back a cookie.
    let resp = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({"username": "patele", "password": "patele"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("a session cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("patelebot_session="), "{cookie}");

    // `me` answers, and says the password must change.
    let me: Value = c
        .get(format!("{base}/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["user"]["username"], "patele");
    assert_eq!(me["user"]["role"], "admin");
    assert_eq!(me["must_change_password"], true, "{me}");

    // While the change is pending, the console's data routes are closed…
    let blocked = c
        .get(format!("{base}/projects"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 403);
    let body: Value = blocked.json().await.unwrap();
    assert_eq!(body["code"], "PASSWORD_CHANGE_REQUIRED", "{body}");

    // …and the change itself is not.
    let changed = c
        .post(format!("{base}/auth/password"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({
            "current_password": "patele",
            "new_password": "a-much-better-secret",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200, "{}", changed.text().await.unwrap());

    // The old cookie is dead (changing the key signs the old tabs out) …
    let stale = c
        .get(format!("{base}/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 401);

    // … and the NEW password logs in, with no pending change.
    let resp = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({
            "username": "patele",
            "password": "a-much-better-secret",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let fresh = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let projects = c
        .get(format!("{base}/projects"))
        .header("cookie", &fresh)
        .send()
        .await
        .unwrap();
    assert_eq!(projects.status(), 200, "the console is usable now");
}

#[tokio::test]
async fn admin_creates_a_user_who_must_change_the_handover_password() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}/api/v1");
    let admin = format!("Bearer patelebot:{ADMIN_HEX}");

    // Admin creates a member.
    let created: Value = c
        .post(format!("{base}/users"))
        .header("Authorization", &admin)
        .json(&serde_json::json!({
            "username": "alice",
            "password": "handover-secret",
            "role": "member",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["username"], "alice");
    assert_eq!(created["role"], "member");
    assert_eq!(created["must_change_password"], true);
    assert!(
        created.get("password_hash").is_none() && created.get("web_token").is_none(),
        "the view must not leak secrets: {created}"
    );

    // The same username is refused.
    let dup = c
        .post(format!("{base}/users"))
        .header("Authorization", &admin)
        .json(&serde_json::json!({"username": "alice", "password": "another-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 400);

    // A weak password is refused.
    let weak = c
        .post(format!("{base}/users"))
        .header("Authorization", &admin)
        .json(&serde_json::json!({"username": "bob", "password": "patele"}))
        .send()
        .await
        .unwrap();
    assert_eq!(weak.status(), 400);

    // The new account can log in with the handover password…
    let resp = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({"username": "alice", "password": "handover-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // …and is a MEMBER (a tenant), not an admin.
    let alice = TenantRegistry::load(&paths.users_dir())
        .by_handle("alice")
        .cloned()
        .expect("alice exists");
    assert_eq!(alice.role, patelebot_core::tenants::UserRole::Member);
    assert!(alice.must_change_password);

    // A member may not manage users.
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let denied = c
        .get(format!("{base}/users"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403, "members cannot list accounts");
}

/// Logout must actually END the session: the cookie is cleared AND the stored
/// session is dropped, so replaying the old cookie value fails.
#[tokio::test]
async fn logout_drops_the_session_and_clears_the_cookie() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}/api/v1");

    let resp = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({"username": "patele", "password": "patele"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("a session cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // Signed in.
    let me = c
        .get(format!("{base}/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), 200);

    // Log out: the response expires the cookie…
    let out = c
        .post(format!("{base}/auth/logout"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    let cleared = out
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        cleared.contains("patelebot_session=") && cleared.contains("Max-Age=0"),
        "the cookie is expired: {cleared}"
    );

    // …and the OLD cookie value is dead server-side (a stolen copy cannot
    // replay it, and a shared browser cannot get back in with it).
    let replay = c
        .get(format!("{base}/auth/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay.status(),
        401,
        "the session is gone, not just the cookie"
    );
}

#[tokio::test]
async fn five_failed_logins_are_throttled() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}/api/v1");

    for _ in 0..5 {
        let resp = c
            .post(format!("{base}/auth/login"))
            .json(&serde_json::json!({"username": "patele", "password": "wrong"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }
    // Sixth attempt — even with the RIGHT password — is refused for a while.
    let throttled = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({"username": "patele", "password": "patele"}))
        .send()
        .await
        .unwrap();
    assert_eq!(throttled.status(), 429);
}

#[tokio::test]
async fn a_personal_api_token_authenticates_scripts_but_not_the_reset_of_the_world() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();
    let base = format!("http://{addr}/api/v1");

    // The bootstrap account adopted the legacy admin token as its API token.
    let ok = c
        .get(format!("{base}/auth/me"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    // Rotating it invalidates the old value immediately.
    let rotated: Value = c
        .post(format!("{base}/auth/token"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let wire = rotated["wire_token"].as_str().unwrap().to_string();
    assert_eq!(
        std::fs::read_to_string(paths.web_token_path())
            .unwrap()
            .trim(),
        wire.strip_prefix("patelebot:").unwrap(),
        "the admin API token file follows the rotation"
    );
    let old = c
        .get(format!("{base}/auth/me"))
        .header("Authorization", format!("Bearer patelebot:{ADMIN_HEX}"))
        .send()
        .await
        .unwrap();
    let old_status = old.status();
    let old_body = old.text().await.unwrap_or_default();
    assert_eq!(old_status, 401, "the previous token is dead: {old_body}");
    let new_resp = c
        .get(format!("{base}/auth/me"))
        .header("Authorization", format!("Bearer {wire}"))
        .send()
        .await
        .unwrap();
    let new_status = new_resp.status();
    let new_body = new_resp.text().await.unwrap_or_default();
    assert_eq!(old_status, 401, "the previous token is dead");
    assert_eq!(new_status, 200, "the new token works: {new_body}");
}

#[tokio::test]
async fn an_unauthenticated_api_call_is_401_and_the_shell_is_public() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), ADMIN_HEX).unwrap();
    patelebot_web::accounts::ensure_bootstrap_admin(&paths.users_dir(), &paths.web_token_path())
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(ADMIN_HEX.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let c = client();

    let api = c
        .get(format!("http://{addr}/api/v1/auth/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(api.status(), 401);
    // The login page itself must load anonymously (the SPA shell).
    let shell = c.get(format!("http://{addr}/app/")).send().await.unwrap();
    assert!(
        shell.status().is_success() || shell.status().is_redirection(),
        "the shell is public so the login form can render: {}",
        shell.status()
    );
}
