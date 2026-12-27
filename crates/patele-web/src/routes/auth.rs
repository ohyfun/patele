//! Account endpoints — the browser's way in.
//!
//! `POST /api/v1/auth/login` is the only unauthenticated write in the console:
//! it trades a username + password for an opaque session cookie. Everything
//! else here works on the CURRENT account:
//!
//! | endpoint | what it does |
//! |---|---|
//! | `POST /auth/logout` | drops the session (the cookie is cleared too) |
//! | `GET  /auth/me` | who am I + do I still have to change my password |
//! | `POST /auth/password` | change my own password (current one required) |
//!
//! Design notes, all deliberate:
//! - Passwords are Argon2id (`accounts::hash_password`); a wrong password and an
//!   unknown username are the same 401 with the same body, so the endpoint does
//!   not enumerate accounts.
//! - Failed logins are throttled per username+client (`accounts::LoginLimiter`):
//!   five failures inside five minutes → 429.
//! - A successful login ROTATES the session (a fresh token, the old one dropped
//!   if the browser presented one) — the standard defence against session
//!   fixation.
//! - Changing a password drops every OTHER session of that account: someone who
//!   changed their password expects the old tabs to be dead.

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use axum_extra::extract::cookie::CookieJar;
use patele_core::tenants::{TenantRegistry, UserRole};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::accounts::{self, identity_of};
use crate::auth::{session_cookie, session_cookie_value};
use crate::state::AppState;

/// The account as the API exposes it (never the hash, never the token).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AccountView {
    pub id: String,
    pub username: String,
    pub role: &'static str,
    /// The caller must change the password before anything else works.
    pub must_change_password: bool,
    /// Whether an API token exists (the value itself is only ever shown once).
    pub has_api_token: bool,
    pub created_at: String,
}

impl AccountView {
    pub fn of(tenant: &patele_core::tenants::Tenant) -> Self {
        Self {
            id: tenant.id.clone(),
            username: tenant.handle.clone(),
            role: match tenant.role {
                UserRole::Admin => "admin",
                UserRole::Member => "member",
            },
            must_change_password: tenant.must_change_password,
            has_api_token: !tenant.web_token.is_empty(),
            created_at: tenant.created_at.to_rfc3339(),
        }
    }
}

/// `POST /api/v1/auth/login` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginForm {
    pub username: String,
    pub password: String,
}

/// `POST /api/v1/auth/login` → sets the session cookie.
#[utoipa::path(
    post,
    path = "/api/v1/auth/login",
    tag = "auth",
    request_body = LoginForm,
    responses(
        (status = 200, description = "Logged in; the session rides a Set-Cookie", body = serde_json::Value),
        (status = 401, description = "Wrong username or password"),
        (status = 429, description = "Too many failed attempts — retry later"),
    ),
)]
pub(crate) async fn handle_login(
    State(app): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<LoginForm>,
) -> Response {
    if !app.auth.enabled {
        // Loopback / --no-auth: the operator already IS the owner.
        return Json(json!({
            "user": { "id": "admin", "username": "admin", "role": "admin",
                      "must_change_password": false, "has_api_token": false,
                      "created_at": "" },
            "auth_disabled": true,
        }))
        .into_response();
    }
    let username = body.username.trim().to_string();
    if username.is_empty() || body.password.is_empty() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid username or password"})),
        )
            .into_response();
    }
    // Throttle per ACCOUNT, not per client-supplied header: `X-Forwarded-For` is
    // attacker-controlled, so keying on it let a stored credential guess rotate
    // the header forever.
    let _ = &headers;
    let throttle_key = username.to_ascii_lowercase();
    if app.auth.limiter.blocked(&throttle_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "300")],
            Json(json!({"error": "too many failed attempts — try again later"})),
        )
            .into_response();
    }
    let users_dir = app.paths.users_dir();
    let registry = TenantRegistry::load(&users_dir);
    let tenant = registry.by_handle(&username).cloned();
    let verified = tenant
        .as_ref()
        .map(|t| accounts::verify_password(t.password_hash.as_deref(), &body.password))
        .unwrap_or(false);
    let Some(tenant) = tenant.filter(|_| verified) else {
        app.auth.limiter.fail(&throttle_key);
        // One answer for "no such user" and "wrong password": no enumeration.
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid username or password"})),
        )
            .into_response();
    };
    app.auth.limiter.succeed(&throttle_key);
    // Session fixation: a browser that presents an old session gets a new one.
    if let Some(old) = session_cookie(&jar) {
        app.auth.sessions.destroy(old);
    }
    let token = app.auth.sessions.create(&tenant.id);
    let view = AccountView::of(&tenant);
    (
        CookieJar::new().add(session_cookie_value(&token)),
        Json(json!({
            "user": view,
            "must_change_password": tenant.must_change_password,
        })),
    )
        .into_response()
}

/// `POST /api/v1/auth/logout` — drop the session and clear the cookie.
#[utoipa::path(
    post,
    path = "/api/v1/auth/logout",
    tag = "auth",
    responses((status = 200, description = "Logged out", body = serde_json::Value)),
)]
pub(crate) async fn handle_logout(State(app): State<AppState>, jar: CookieJar) -> Response {
    if let Some(raw) = session_cookie(&jar) {
        app.auth.sessions.destroy(raw);
    }
    (
        CookieJar::new().add(crate::auth::cleared_session_cookie()),
        Json(json!({"logged_out": true})),
    )
        .into_response()
}

/// `GET /api/v1/auth/me` — the current account (the SPA's boot call).
#[utoipa::path(
    get,
    path = "/api/v1/auth/me",
    tag = "auth",
    responses(
        (status = 200, description = "The signed-in account", body = serde_json::Value),
        (status = 401, description = "Not signed in"),
    ),
)]
pub(crate) async fn handle_me(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> Response {
    if !app.auth.enabled {
        return Json(json!({
            "user": { "id": "admin", "username": "admin", "role": "admin",
                      "must_change_password": false, "has_api_token": false,
                      "created_at": "" },
            "auth_disabled": true,
        }))
        .into_response();
    }
    let users_dir = app.paths.users_dir();
    let registry = TenantRegistry::load(&users_dir);
    // The admin API token is not an account row: answer with a synthetic admin.
    let tenant = registry.by_id(&identity.id).cloned().or_else(|| {
        identity
            .is_admin
            .then(|| {
                registry
                    .list()
                    .iter()
                    .find(|t| t.role == UserRole::Admin)
                    .cloned()
            })
            .flatten()
    });
    match tenant {
        Some(tenant) => Json(json!({
            "user": AccountView::of(&tenant),
            "must_change_password": tenant.must_change_password,
        }))
        .into_response(),
        None => Json(json!({
            "user": { "id": "admin", "username": "admin", "role": "admin",
                      "must_change_password": false, "has_api_token": true,
                      "created_at": "" },
            "must_change_password": false,
        }))
        .into_response(),
    }
}

/// `POST /api/v1/auth/password` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ChangePasswordForm {
    pub current_password: String,
    pub new_password: String,
}

/// `POST /api/v1/auth/password` — change the CURRENT account's password.
///
/// The current password is always required (also on the forced first change:
/// the caller has it, and requiring it keeps a hijacked tab from re-keying the
/// account). On success every OTHER session of the account is dropped.
#[utoipa::path(
    post,
    path = "/api/v1/auth/password",
    tag = "auth",
    request_body = ChangePasswordForm,
    responses(
        (status = 200, description = "Password changed", body = serde_json::Value),
        (status = 400, description = "Policy violation (too short / same as the old one)"),
        (status = 401, description = "Wrong current password"),
    ),
)]
pub(crate) async fn handle_change_password(
    State(app): State<AppState>,
    jar: CookieJar,
    Extension(identity): Extension<crate::auth::Identity>,
    account: Option<Extension<crate::auth::AuthenticatedAccount>>,
    Json(body): Json<ChangePasswordForm>,
) -> Response {
    if !app.auth.enabled {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "auth is disabled"})),
        )
            .into_response();
    }
    let users_dir = app.paths.users_dir();
    let mut registry = TenantRegistry::load(&users_dir);
    let Some(id) = account
        .map(|Extension(row)| row.0)
        .or_else(|| resolve_account_id(&app, &identity, &registry))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unknown account"})),
        )
            .into_response();
    };
    let Some(tenant) = registry.by_id(&id).cloned() else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unknown account"})),
        )
            .into_response();
    };
    if !accounts::verify_password(tenant.password_hash.as_deref(), &body.current_password) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "current password is wrong"})),
        )
            .into_response();
    }
    if let Some(problem) = accounts::password_problem(&tenant.handle, &body.new_password) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": problem}))).into_response();
    }
    if accounts::verify_password(tenant.password_hash.as_deref(), &body.new_password) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the new password must differ from the current one"})),
        )
            .into_response();
    }
    let Ok(hash) = accounts::hash_password(&body.new_password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not store the password"})),
        )
            .into_response();
    };
    registry.set_password(&tenant.id, Some(hash), false);
    if let Err(err) = registry.save_one(&users_dir, &tenant.id) {
        tracing::warn!(user = %tenant.id, %err, "password change: persist failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not store the password"})),
        )
            .into_response();
    }
    // Every OTHER tab is signed out: the account's secret just changed. The
    // caller's own session (their cookie) stays valid — otherwise the tab they
    // changed the password in was immediately logged out.
    let current_token = jar
        .get(crate::accounts::SESSION_COOKIE)
        .map(|cookie| cookie.value().to_string());
    app.auth
        .sessions
        .destroy_user_except(&tenant.id, current_token.as_deref());
    Json(json!({"changed": true})).into_response()
}

/// Which account row does this caller act on? A session/tenant token names one
/// directly; the admin API token (which has no row) acts on the first admin.
fn resolve_account_id(
    app: &AppState,
    identity: &crate::auth::Identity,
    registry: &TenantRegistry,
) -> Option<String> {
    if registry.by_id(&identity.id).is_some() {
        return Some(identity.id.clone());
    }
    if identity.is_admin {
        let _ = app;
        return registry
            .list()
            .iter()
            .find(|t| t.role == UserRole::Admin)
            .map(|t| t.id.clone());
    }
    None
}

/// Helper for the users routes: the identity an account resolves to. Kept here
/// so the mapping lives next to the login code that depends on it.
pub fn identity_for(tenant: &patele_core::tenants::Tenant) -> crate::auth::Identity {
    identity_of(tenant)
}
