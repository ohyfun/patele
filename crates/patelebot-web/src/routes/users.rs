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
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use patelebot_core::tenants::{Tenant, TenantRegistry, TenantTelegram};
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
    if username.is_empty() || username.chars().count() > 32 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "username must be 1-32 characters"})),
        )
            .into_response();
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "username may contain letters, digits, dot, dash, underscore"})),
        )
            .into_response();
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

/// `PUT /api/v1/me/im` (+ admin `/users/{id}/im`) body — v0.8.20 F2.
///
/// Per-platform PATCH semantics: **absent = leave that platform alone**,
/// explicit `null` = clear it. It used to be whole-body REPLACE, which lost
/// data every time: the form never pre-fills a secret (they are write-only),
/// so a tenant re-saving a new token without the key silently destroyed their
/// bot. Clearing stays possible, it just has to be said out loud.
///
/// The Telegram token is `getMe`-validated (against the SAME base as the global
/// config route) before anything is written.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PutTenantImForm {
    /// The tenant's own Telegram bot token. Absent → unchanged; `null` or
    /// empty → no Telegram bot.
    #[serde(default, deserialize_with = "explicit_option")]
    #[schema(value_type = Option<String>)]
    pub telegram_bot_token: Option<Option<String>>,
}

/// Deserialize a field so an ABSENT key and an explicit `null` stay
/// distinguishable: `None` = the caller said nothing, `Some(None)` = the caller
/// said "clear it". `#[serde(default)]` supplies the absent case.
fn explicit_option<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

fn normalize_ids(ids: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Validate + REPLACE a tenant's per-user IM creds, then persist. Shared by the
/// self-serve (`/me/im`) and admin (`/users/{id}/im`) handlers.
async fn apply_tenant_im(app: &AppState, tenant_id: &str, form: PutTenantImForm) -> Response {
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    let Some(current) = reg.by_id(tenant_id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown tenant: {tenant_id}")})),
        )
            .into_response();
    };

    // Validate Telegram against `getMe` BEFORE touching disk (reuse the same
    // onboarding validator + base the global config route uses).
    let telegram = match form.telegram_bot_token {
        // Absent → this save is not about Telegram.
        None => current.telegram.clone(),
        Some(raw) => match raw.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(tok) => match patelebot_im::onboarding::telegram_validate_token_with_base(
                tok,
                &super::im_config::telegram_api_base(),
            )
            .await
            {
                Ok(_username) => Some(TenantTelegram {
                    bot_token: tok.to_string(),
                    // Keep the chat binding across a token change: a Telegram
                    // `chat_id` identifies the PERSON, not the bot, so making
                    // them re-bind after every save is pure friction. Cleared
                    // only by clearing the bot itself.
                    allowed_chat_ids: current
                        .telegram
                        .as_ref()
                        .map(|t| t.allowed_chat_ids.clone())
                        .unwrap_or_default(),
                    // A token change must not reset the group-reply switch.
                    require_mention: current.telegram.as_ref().is_some_and(|t| t.require_mention),
                }),
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": format!("Telegram token rejected: {err}")})),
                    )
                        .into_response()
                }
            },
            None => None,
        },
    };
    let has_telegram = telegram.is_some();
    // An unbound Telegram bot answers nobody (fail-closed) — say so in the
    // response instead of letting the tenant discover it as silence.
    let telegram_unbound = telegram
        .as_ref()
        .is_some_and(|t| t.allowed_chat_ids.is_empty());

    reg.set_telegram(tenant_id, telegram);
    if let Err(err) = reg.save_one(&path, tenant_id) {
        tracing::error!(%err, "PUT tenant im: registry save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    // v0.8.20 F2 — hot-reload: nudge the daemon to (re)start this tenant's bot
    // listener now (the reload reads tenants.json + diffs the per-tenant bots, so
    // it picks up exactly this change). Best-effort: `false` when the web runs
    // standalone (no daemon gateway handle) — then the bot starts on the next
    // daemon reload/restart.
    let reloaded = match app.gateway.as_ref() {
        Some(gw) => gw.lock().await.request_im_reload(),
        None => false,
    };
    Json(json!({
        "ok": true,
        "telegram": has_telegram,
        "telegram_unbound": telegram_unbound,
        "reloaded": reloaded,
        "note": if reloaded {
            "saved; your bot listener is (re)starting now"
        } else {
            "saved; takes effect on the next daemon reload/restart"
        },
    }))
    .into_response()
}

/// `PUT /api/v1/me/im` — the caller sets its OWN per-user IM bot (self-serve).
/// Tenants only: the admin/owner's bot is the global one (`/api/v1/config/im`),
/// so an admin caller is 400'd here.
#[utoipa::path(
    put,
    path = "/api/v1/me/im",
    tag = "users",
    request_body(content = PutTenantImForm, description = "The caller's full per-user IM config (replace)"),
    responses(
        (status = 200, description = "Validated + persisted; `{ok, telegram, restart_required, note}`", body = serde_json::Value),
        (status = 400, description = "Admin caller (uses /config/im) / Telegram token rejected"),
        (status = 404, description = "Caller is not a registered tenant"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_put_me_im(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Json(form): Json<PutTenantImForm>,
) -> Response {
    if identity.is_admin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the owner's bot is the global bot — set it via /api/v1/config/im"})),
        )
            .into_response();
    }
    apply_tenant_im(&app, &identity.id, form).await
}

/// `GET /api/v1/me/im` — the caller's OWN per-user IM bots, masked (never a
/// token), in the same shape as the owner's `GET /config/im`: which bots exist,
/// who they answer, and whether each one needs an @-mention in a group.
#[utoipa::path(
    get,
    path = "/api/v1/me/im",
    tag = "users",
    responses(
        (status = 200, description = "Masked per-user IM status", body = super::im_config::ImConfigStatus),
        (status = 400, description = "Admin caller (uses /config/im)"),
        (status = 404, description = "Caller is not a registered tenant"),
    ),
)]
pub(crate) async fn handle_get_me_im(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    if identity.is_admin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the owner's bot is the global bot — read it via /api/v1/config/im"})),
        )
            .into_response();
    }
    let reg = TenantRegistry::load(&app.paths.users_dir());
    let Some(tenant) = reg.by_id(&identity.id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown tenant: {}", identity.id)})),
        )
            .into_response();
    };
    use super::im_config::{im_status, telegram_status};
    Json(im_status(tenant.telegram.as_ref().map(|t| {
        telegram_status(&t.bot_token, t.allowed_chat_ids.clone(), t.require_mention)
    })))
    .into_response()
}

/// `PUT /api/v1/me/im/{platform}/require-mention` — flip the group-reply
/// switch of the caller's OWN bot on one IM, without re-entering its tokens.
#[utoipa::path(
    put,
    path = "/api/v1/me/im/{platform}/require-mention",
    tag = "users",
    params(("platform" = String, Path, description = "telegram")),
    request_body(content = super::im_config::RequireMentionForm, description = "The desired switch value"),
    responses(
        (status = 200, description = "Saved; `{ok, platform, require_mention, reloaded, note}`", body = serde_json::Value),
        (status = 400, description = "Admin caller / unknown platform / that bot is not configured yet"),
        (status = 404, description = "Caller is not a registered tenant"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_put_me_require_mention(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Path(platform): Path<String>,
    Json(form): Json<super::im_config::RequireMentionForm>,
) -> Response {
    if identity.is_admin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the owner's bot is the global bot — set it via /api/v1/config/im"})),
        )
            .into_response();
    }
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    let Some(mut tenant) = reg.by_id(&identity.id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown tenant: {}", identity.id)})),
        )
            .into_response();
    };
    let slot = match platform.as_str() {
        "telegram" => tenant.telegram.as_mut().map(|c| &mut c.require_mention),
        _ => return super::im_config::unknown_platform_400(&platform),
    };
    let Some(slot) = slot else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("no {platform} bot configured; save its credentials first")})),
        )
            .into_response();
    };
    *slot = form.require_mention;
    reg.set_telegram(&identity.id, tenant.telegram);
    if let Err(err) = reg.save_one(&path, &identity.id) {
        tracing::error!(%err, "PUT /api/v1/me/im/{{platform}}/require-mention: registry save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    let reloaded = match app.gateway.as_ref() {
        Some(gw) => gw.lock().await.request_im_reload(),
        None => false,
    };
    Json(json!({
        "ok": true,
        "platform": platform,
        "require_mention": form.require_mention,
        "reloaded": reloaded,
        "note": if reloaded {
            "saved; your bot listener is (re)starting now"
        } else {
            "saved; takes effect on the next daemon reload/restart"
        },
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct CandidateQuery {
    #[serde(default)]
    pub since: Option<u64>,
}

/// `PUT /api/v1/me/im/telegram/allowed-chats` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TelegramAllowedChatsForm {
    #[serde(default)]
    pub allowed_chat_ids: Vec<String>,
}

/// One id this tenant's bot saw and rejected — the thing to put in the
/// allowlist.
#[derive(Debug, Serialize, ToSchema)]
pub struct SenderCandidate {
    /// The id to allow: a Telegram `chat_id`.
    pub sender_id: String,
    /// Legacy alias of [`Self::sender_id`] kept so existing clients reading
    /// this shape keep working.
    pub open_id: String,
    pub seen_at: u64,
    pub message_id: String,
    pub chat_id_last4: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SenderCandidatesResponse {
    pub candidates: Vec<SenderCandidate>,
}

fn last4(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(4);
    chars[start..].iter().collect()
}

pub(crate) fn probe_path(app: &AppState) -> std::path::PathBuf {
    app.paths.im_state_dir().join("rejected-senders.jsonl")
}

/// Read the newest rejected senders one channel saw, newest first, deduped by
/// sender and capped. One reader for every platform: the daemon writes a single
/// `RejectedSenderProbe` shape, so platforms differ only in the `channel` key
/// passed in.
pub(crate) fn read_sender_candidates(
    path: &std::path::Path,
    channel: &str,
    since: Option<u64>,
) -> Vec<SenderCandidate> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut by_sender: std::collections::HashMap<String, SenderCandidate> =
        std::collections::HashMap::new();
    for line in raw.lines() {
        let Ok(probe) = serde_json::from_str::<patelebot_im::transport::RejectedSenderProbe>(line)
        else {
            continue;
        };
        if probe.channel != channel {
            continue;
        }
        if since.is_some_and(|min| probe.timestamp < min) {
            continue;
        }
        let candidate = SenderCandidate {
            sender_id: probe.sender_id.clone(),
            open_id: probe.sender_id.clone(),
            seen_at: probe.timestamp,
            message_id: probe.message_id,
            chat_id_last4: last4(&probe.chat_id),
        };
        match by_sender.get(&probe.sender_id) {
            Some(existing) if existing.seen_at >= candidate.seen_at => {}
            _ => {
                by_sender.insert(probe.sender_id, candidate);
            }
        }
    }
    let mut out: Vec<SenderCandidate> = by_sender.into_values().collect();
    out.sort_by(|a, b| {
        b.seen_at
            .cmp(&a.seen_at)
            .then(a.sender_id.cmp(&b.sender_id))
    });
    out.truncate(10);
    out
}

/// `GET /api/v1/me/im/telegram/chat-id-candidates` — tenants poll this while
/// binding their own Telegram bot. A per-tenant bot is fail-closed, so until a
/// chat is allowlisted every inbound message is dropped and recorded here; the
/// tenant DMs their bot, sees their own `chat_id` appear, and allows it.
///
/// This uses the rejected-sender probe rather than the admin's `getUpdates`
/// capture on purpose: the live channel is already the one seeing the message,
/// so there is no second poller racing it for the same updates.
#[utoipa::path(
    get,
    path = "/api/v1/me/im/telegram/chat-id-candidates",
    tag = "users",
    params(("since" = Option<u64>, Query, description = "Only candidates at/after this Unix timestamp")),
    responses(
        (status = 200, description = "Recent rejected Telegram chat ids for this tenant", body = SenderCandidatesResponse),
        (status = 400, description = "Admin caller (uses global config)"),
    ),
)]
pub(crate) async fn handle_get_me_telegram_chat_id_candidates(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Query(query): Query<CandidateQuery>,
) -> Response {
    if identity.is_admin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the owner's bot is the global bot — use /api/v1/config/im/telegram/chat-id"})),
        )
            .into_response();
    }
    let channel = format!("telegram@{}", identity.id);
    Json(SenderCandidatesResponse {
        candidates: read_sender_candidates(&probe_path(&app), &channel, query.since),
    })
    .into_response()
}

/// `PUT /api/v1/me/im/telegram/allowed-chats` — set the caller's own Telegram
/// chat allowlist without re-entering the bot token (the token is never echoed,
/// so asking for it again to bind a chat would be a dead end).
#[utoipa::path(
    put,
    path = "/api/v1/me/im/telegram/allowed-chats",
    tag = "users",
    request_body(content = TelegramAllowedChatsForm, description = "Full desired allowed_chat_ids list"),
    responses(
        (status = 200, description = "Allowlist updated; `{ok, telegram, reloaded, note}`", body = serde_json::Value),
        (status = 400, description = "Admin caller / no Telegram bot configured"),
        (status = 404, description = "Caller is not a registered tenant"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_put_me_telegram_allowed_chats(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Json(form): Json<TelegramAllowedChatsForm>,
) -> Response {
    if identity.is_admin {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the owner's bot is the global bot — set it via /api/v1/config/im"})),
        )
            .into_response();
    }
    let path = app.paths.users_dir();
    let mut reg = TenantRegistry::load(&path);
    let Some(tenant) = reg.by_id(&identity.id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown tenant: {}", identity.id)})),
        )
            .into_response();
    };
    let Some(mut telegram) = tenant.telegram else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "no Telegram bot configured; save the bot token first"})),
        )
            .into_response();
    };
    telegram.allowed_chat_ids = normalize_ids(form.allowed_chat_ids);
    let allow_count = telegram.allowed_chat_ids.len();
    reg.set_telegram(&identity.id, Some(telegram));
    if let Err(err) = reg.save_one(&path, &identity.id) {
        tracing::error!(%err, "PUT /api/v1/me/im/telegram/allowed-chats: registry save failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err}")})),
        )
            .into_response();
    }
    let reloaded = match app.gateway.as_ref() {
        Some(gw) => gw.lock().await.request_im_reload(),
        None => false,
    };
    Json(json!({
        "ok": true,
        "telegram": true,
        "allowed_chat_id_count": allow_count,
        "reloaded": reloaded,
        "note": if reloaded {
            "saved; your Telegram bot listener is (re)starting now"
        } else {
            "saved; takes effect on the next daemon reload/restart"
        },
    }))
    .into_response()
}

/// `PUT /api/v1/users/{id}/im` — the admin sets a tenant's per-user IM bot.
#[utoipa::path(
    put,
    path = "/api/v1/users/{id}/im",
    tag = "users",
    params(("id" = String, Path, description = "Tenant id")),
    request_body(content = PutTenantImForm, description = "The tenant's full per-user IM config (replace)"),
    responses(
        (status = 200, description = "Validated + persisted", body = serde_json::Value),
        (status = 400, description = "Telegram token rejected"),
        (status = 403, description = "Not the admin/owner"),
        (status = 404, description = "Unknown tenant"),
        (status = 500, description = "Registry write failed"),
    ),
)]
pub(crate) async fn handle_put_user_im(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Path(id): Path<String>,
    Json(form): Json<PutTenantImForm>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    apply_tenant_im(&app, &id, form).await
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
