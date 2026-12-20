//! User management (admin only) — accounts, not tokens.
//!
//! - `GET    /api/v1/users`              → every account (never a password/token)
//! - `POST   /api/v1/users`              → create `{username, password, role?}`
//! - `POST   /api/v1/users/{id}/password` → reset a password (forces a change)
//! - `DELETE /api/v1/users/{id}`         → delete the account + its sessions
//!
//! Accounts live one-file-per-user under `~/.patelebot/secrets/users/` (see
//! `patelebot_core::tenants::Tenant`): the password is an Argon2id hash, the
//! personal API token is kept for scripts, and the ROLE decides whether the
//! account runs the instance (`admin`) or only sees what it owns (`member`).
//!
//! The runtime user-management surface is web/REST only — there is deliberately
//! no `patelebot user` CLI (the CLI stays bootstrap-only).

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use patelebot_core::tenants::{Tenant, TenantRegistry};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::auth::{deny_non_admin, Identity};
use crate::state::AppState;

/// One account as the API exposes it — **never** the password hash and
/// **never** the API token (that one is shown once, by `/auth/token`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TenantView {
    pub id: String,
    pub username: String,
    /// `admin` (runs the instance) or `member` (sees only what it owns).
    pub role: &'static str,
    /// A password change is pending (fresh account / admin reset).
    pub must_change_password: bool,
    /// Whether a personal API token exists (the value is never re-listed).
    pub has_api_token: bool,
    /// Linked IM chat (`"channel:chat_id"`), if any — the same person's IM.
    pub linked_chat: Option<String>,
    pub created_at: String,
}

impl From<&Tenant> for TenantView {
    fn from(t: &Tenant) -> Self {
        Self {
            id: t.id.clone(),
            username: t.handle.clone(),
            role: match t.role {
                patelebot_core::tenants::UserRole::Admin => "admin",
                patelebot_core::tenants::UserRole::Member => "member",
            },
            must_change_password: t.must_change_password,
            has_api_token: !t.web_token.is_empty(),
            linked_chat: t.linked_chat.clone(),
            created_at: t.created_at.to_rfc3339(),
        }
    }
}

/// `POST /api/v1/users` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateUserForm {
    pub username: String,
    pub password: String,
    /// `admin` | `member`; absent = `member`.
    #[serde(default)]
    pub role: Option<String>,
}

/// `POST /api/v1/users` — create an account (admin only).
///
/// The password is stored as an Argon2id hash and the account is created with
/// `must_change_password`, so the admin-chosen password is a one-time handover:
/// the new user is forced to set their own on first login.
#[utoipa::path(
    post,
    path = "/api/v1/users",
    tag = "users",
    request_body(content = CreateUserForm, description = "`{username, password, role?}`"),
    responses(
        (status = 201, description = "Created account", body = TenantView),
        (status = 400, description = "Empty username, taken username or weak password"),
        (status = 403, description = "Not the admin/owner"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_create_user(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Json(form): Json<CreateUserForm>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let username = form.username.trim().to_string();
    if let Err(problem) = patelebot_core::workspaces::validate_username(&username) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": problem}))).into_response();
    }
    if let Some(problem) = crate::accounts::password_problem(&username, &form.password) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": problem}))).into_response();
    }
    let role = match form.role.as_deref() {
        None | Some("") | Some("member") => patelebot_core::tenants::UserRole::Member,
        Some("admin") => patelebot_core::tenants::UserRole::Admin,
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("unknown role `{other}`")})),
            )
                .into_response()
        }
    };
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    if reg.handle_taken(&username, None) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "that username is already taken"})),
        )
            .into_response();
    }
    let Ok(hash) = crate::accounts::hash_password(&form.password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not store the password"})),
        )
            .into_response();
    };
    let tenant = reg.add(&username);
    reg.set_role(&tenant.id, role);
    reg.set_password(&tenant.id, Some(hash), true);
    // Every new user gets `<workspace_root>/<username>/default` as their
    // default workspace, registered as a project owned by that account.
    let workspace_owner = patelebot_core::identity::owner_tag(
        &tenant.id,
        role == patelebot_core::tenants::UserRole::Admin,
    );
    if let Err(err) = patelebot_core::workspaces::create_default_workspace(
        &app.paths,
        &username,
        Some(&workspace_owner),
    ) {
        tracing::error!(%err, "POST /api/v1/users: default workspace creation failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("create default workspace failed: {err}")})),
        )
            .into_response();
    }
    // Only the new account's file — a full sweep here would delete anyone else
    // created since this registry was loaded.
    if let Err(err) = reg.save_one(&path, &tenant.id) {
        tracing::error!(%err, "POST /api/v1/users: registry save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    let created = reg.by_id(&tenant.id).cloned().unwrap_or(tenant);
    (StatusCode::CREATED, Json(TenantView::from(&created))).into_response()
}

/// `GET /api/v1/users` — every account (admin only; never a password/token).
#[utoipa::path(
    get,
    path = "/api/v1/users",
    tag = "users",
    responses(
        (status = 200, description = "Accounts `[{id, username, role, must_change_password, has_api_token, linked_chat, created_at}]`", body = Vec<TenantView>),
        (status = 403, description = "Not the admin/owner"),
    ),
)]
pub(crate) async fn handle_list_users(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let reg = TenantRegistry::load(&app.paths.users_dir());
    let views: Vec<TenantView> = reg.list().iter().map(TenantView::from).collect();
    Json(views).into_response()
}

/// `POST /api/v1/users/{id}/password` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ResetPasswordForm {
    pub password: String,
}

/// `POST /api/v1/users/{id}/password` — admin-issued password reset.
///
/// Sets a new password and forces a change on the account's next login, so the
/// admin never knows the password the user ends up with. Every session of that
/// account is dropped: a reset is what you do when a credential leaked.
#[utoipa::path(
    post,
    path = "/api/v1/users/{id}/password",
    tag = "users",
    params(("id" = String, Path, description = "Account id")),
    request_body = ResetPasswordForm,
    responses(
        (status = 200, description = "Reset; the user must change it at next login", body = serde_json::Value),
        (status = 400, description = "Weak password"),
        (status = 403, description = "Not the admin/owner"),
        (status = 404, description = "Unknown account"),
    ),
)]
pub(crate) async fn handle_reset_user_password(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Path(id): Path<String>,
    Json(form): Json<ResetPasswordForm>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    let Some(tenant) = reg.by_id(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown account: {id}")})),
        )
            .into_response();
    };
    if let Some(problem) = crate::accounts::password_problem(&tenant.handle, &form.password) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": problem}))).into_response();
    }
    let Ok(hash) = crate::accounts::hash_password(&form.password) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not store the password"})),
        )
            .into_response();
    };
    reg.set_password(&id, Some(hash), true);
    if let Err(err) = reg.save_one(&path, &id) {
        tracing::error!(%err, "POST /api/v1/users/:id/password: save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    app.auth.sessions.destroy_user(&id);
    Json(json!({"reset": true, "must_change_password": true})).into_response()
}

/// `DELETE /api/v1/users/{id}` — delete an account (admin only). 404 if unknown.
///
/// Its sessions are dropped with it: a deleted account must not keep a live tab.
#[utoipa::path(
    delete,
    path = "/api/v1/users/{id}",
    tag = "users",
    params(("id" = String, Path, description = "Tenant id")),
    responses(
        (status = 200, description = "Removed `{removed:true}`", body = serde_json::Value),
        (status = 403, description = "Not the admin/owner"),
        (status = 404, description = "Unknown tenant"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_delete_user(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Path(id): Path<String>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    if !reg.remove(&id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown tenant: {id}")})),
        )
            .into_response();
    }
    app.auth.sessions.destroy_user(&id);
    if let Err(err) = reg.save(&path) {
        tracing::error!(%err, "DELETE /api/v1/users: registry save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    Json(json!({"removed": true})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use patelebot_core::tenants::TenantRegistry;

    #[test]
    fn deny_non_admin_blocks_tenants_allows_admin() {
        assert!(deny_non_admin(&Identity::admin()).is_none());
        assert!(deny_non_admin(&Identity::tenant("u1".into())).is_some());
    }

    #[test]
    fn tenant_view_never_serializes_the_token() {
        let mut reg = TenantRegistry::default();
        let t = reg.add("alice");
        let v = TenantView::from(&t);
        assert_eq!(v.username, "alice");
        assert_eq!(v.role, "member");
        assert!(
            v.has_api_token,
            "a created account gets a personal API token"
        );
        assert_eq!(v.id, t.id);
        // The view carries NO secret: neither the token VALUE nor the password
        // hash field. (`has_api_token` is a boolean, not the credential.)
        let json = serde_json::to_string(&v).unwrap();
        assert!(
            !json.contains(&t.web_token),
            "must not leak the token: {json}"
        );
        assert!(
            !json.contains("password_hash"),
            "must not leak the hash: {json}"
        );
        assert!(
            !json.contains("web_token"),
            "must not leak the field: {json}"
        );
    }
}
