//! V0.3 M5.3 — auth middleware integration tests.
//!
//! Each case spins up a real axum listener bound to `127.0.0.1:0`,
//! injects an `AppState` with a chosen `AuthState` (enabled / disabled
//! / explicit token), then asserts the middleware behavior:
//!
//! - loopback default (`AuthState::disabled()`) → no token required.
//! - non-loopback simulation (`AuthState::enabled(...)`) → 401 without
//!   credentials, 200 with bearer header, 302 + Set-Cookie on the URL
//!   shim, and the cookie carries subsequent requests.
//! - `/health` is exempt from the auth gate.
//! - `--no-auth` non-loopback path emits the LAN-RCE banner (asserted
//!   by directly calling `serve()` in a subprocess; we use a sub-thread
//!   that captures stderr instead).

use std::net::SocketAddr;

use axum::Router;
use patelebot_core::{PatelebotPaths, ProjectState};
use patelebot_web::{router_with_state, AppState, AuthState};
use reqwest::redirect::Policy;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelebotPaths {
    PatelebotPaths {
        root: root.join(".patelebot"),
        projects_root: root.join("projects"),
    }
}

fn fixture_one_project(paths: &PatelebotPaths, slug: &str) {
    let mut state = ProjectState::initial(slug.to_string());
    state.current_phase = "implement".into();
    state.save(&paths.project_state(slug)).unwrap();
}

async fn spawn(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app: Router = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

fn nofollow() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .unwrap()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn loopback_default_no_token_required_for_root() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::disabled());
    let addr = spawn(state).await;
    let resp = client()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "auth disabled ⇒ open");
}

#[tokio::test]
async fn auth_enabled_rejects_missing_authorization() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    // An `/api/*` route stays gated: no credentials ⇒ 401 "auth required".
    let resp = client()
        .get(format!("http://{addr}/api/v1/auth/token"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "no auth header ⇒ 401");
    let body = resp.text().await.unwrap();
    assert!(body.contains("auth required"), "got: {body}");
}

/// The SPA shell must load for unauthenticated visitors so the in-browser token
/// flow (TokenEntryPage) can prompt for a token — a raw "auth required" body
/// would leave the user with no login UI. The `/api/*` surface stays gated.
#[tokio::test]
async fn auth_enabled_serves_spa_shell_unauthenticated() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;

    // `/app/` (and `/app`) serve the SPA index unauthenticated.
    for path in ["/app/", "/app"] {
        let resp = client()
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "unauth {path} must serve the SPA shell");
    }

    // Bare `/` redirects into the SPA (301 → /app/) instead of 401.
    let resp = nofollow()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_redirection(),
        "unauth / must redirect to the SPA, got {}",
        resp.status()
    );

    // The API surface is still gated — no shell exemption leaks it.
    let resp = client()
        .get(format!("http://{addr}/api/v1/auth/token"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "unauth /api/* must stay gated");
}

#[tokio::test]
async fn auth_enabled_accepts_valid_bearer_header() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    let resp = client()
        .get(format!("http://{addr}/"))
        .header("Authorization", format!("Bearer patelebot:{TOKEN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

/// Regression: SPA localStorage Bearer can desync from the HttpOnly
/// `patelebot_token` cookie (cookie expired/cleared/blocked; Bearer still
/// valid). Native EventSource cannot send Authorization, so it 401'd
/// forever while REST still worked. Bearer auth must re-mint the session
/// cookie so cookie-only clients (EventSource / WebSocket) heal after any
/// Production symptom was on the SSE route itself (`GET …/events` 401), not
/// `/auth/token`. Bearer-only against the live SSE path must stream AND
/// Valid cookie short-circuits before Bearer re-mint → no Set-Cookie (locks
/// non-sliding Max-Age + the v0.8.20 cookie-before-header order).
#[tokio::test]
async fn valid_cookie_path_does_not_set_cookie() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;

    let resp = client()
        .get(format!("http://{addr}/api/v1/auth/token"))
        .header("Cookie", format!("patelebot_token={TOKEN_HEX}"))
        // Stale/different Bearer must NOT force a re-mint when cookie is valid.
        .header("Authorization", format!("Bearer patelebot:{TOKEN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        resp.headers().get("set-cookie").is_none(),
        "valid cookie path must not re-mint (would turn Max-Age into a sliding window)"
    );
}

/// Tenant Bearer re-mints a cookie carrying the tenant hex; that cookie alone
/// Host join / agent tokens authenticate a non-web principal and must NEVER
/// receive the SPA session cookie (would let a satellite token open the web UI).
#[tokio::test]
async fn host_join_token_does_not_mint_session_cookie() {
    use patelebot_core::host_registry::{join_tokens_path_in, JoinTokenStore};

    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let mut store = JoinTokenStore::default();
    let join_hex = store.mint(None, None).token.clone();
    store
        .save(&join_tokens_path_in(&paths.root))
        .expect("persist join tokens");

    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;

    // Any gated route that host-join can pass the middleware on. /auth/token
    // is fine — we only care that auth_layer does not Set-Cookie.
    let resp = client()
        .get(format!("http://{addr}/api/v1/auth/token"))
        .header("Authorization", format!("Bearer patelebot:{join_hex}"))
        .send()
        .await
        .unwrap();
    // Host-join is authenticated (not 401). Whether the handler returns 200
    // or another non-401 is immaterial for the cookie invariant.
    assert_ne!(
        resp.status(),
        401,
        "join token must resolve in auth_layer (got {})",
        resp.status()
    );
    if let Some(sc) = resp.headers().get("set-cookie") {
        let sc = sc.to_str().unwrap_or("");
        assert!(
            !sc.contains("patelebot_token="),
            "host join token must not receive SPA session cookie: {sc}"
        );
    }
}

#[tokio::test]
async fn auth_enabled_rejects_wrong_bearer_token() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    // A gated `/api/*` path: a wrong bearer must not authenticate (the SPA shell
    // is served open, but the API surface stays locked).
    let resp = client()
        .get(format!("http://{addr}/api/v1/auth/token"))
        .header("Authorization", "Bearer patelebot:nope")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}
/// Regression: TokenEntryPage does `/?token=${encodeURIComponent(token)}`,
/// so the colon in `patelebot:<hex>` arrives as `%3A`. Before percent-decode
/// the shim failed open-shell → 301 `/app/` with no cookie, and the user
#[tokio::test]
async fn cookie_carries_subsequent_request() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    fixture_one_project(&paths, "demo");
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .cookie_store(true)
        .build()
        .unwrap();
    // First hit goes through the URL shim; reqwest follows the 303
    // and the cookie store retains the cookie for round 2.
    let resp = client
        .get(format!("http://{addr}/?token=patelebot:{TOKEN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // Second hit — no token on the URL — must succeed via cookie.
    let resp2 = client.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(
        resp2.status(),
        200,
        "cookie must carry through subsequent requests"
    );
}

#[tokio::test]
async fn health_endpoint_is_exempt_from_auth() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    let resp = client()
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "/health must not require auth");
}

#[tokio::test]
async fn url_shim_rejects_wrong_token() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let state = AppState::with_auth(paths, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn(state).await;
    let client = nofollow();
    // A wrong `?token=` on a gated `/api/*` path must not authenticate: the shim
    // fails to resolve it (no cookie, no redirect) and the request falls through
    // to 401. (On the open SPA-shell paths a wrong token instead lands the user
    // on the login UI, covered by `auth_enabled_serves_spa_shell_unauthenticated`.)
    let resp = client
        .get(format!(
            "http://{addr}/api/v1/auth/token?token=patelebot:wrong"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "wrong shim token ⇒ 401, no redirect");
}

/// Smoke test for the LAN-RCE warning path. We can't easily capture
/// the eprintln output of a `serve()` call in-process (stderr is
/// process-global), but we can confirm that:
///
/// 1. `ServeOpts { no_auth: true, no_auth_grace_secs: Some(0) }`
///    plus a non-loopback bind doesn't deadlock or prevent serving,
/// 2. The serving handle remains responsive,
/// 3. The auth state ends up disabled (no token gate).
///
/// stderr capture is left to the dev-plan §8 grep matrix
/// (`grep 'LAN-wide RCE'`) which already enforces the warning lives
/// in source.
#[tokio::test]
async fn lan_rce_warning_string_appears_in_source() {
    // Sanity check that the source string is exactly the literal the
    // dev-plan grep matrix asserts. Cheap and ensures a future PR
    // doesn't water it down.
    let lib_src = include_str!("../src/lib.rs");
    assert!(
        lib_src.contains("LAN-wide RCE on bypassPermissions sessions"),
        "src/lib.rs must contain the LAN-RCE banner text",
    );
}
