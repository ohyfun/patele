//! patelebot — web IM credential configuration (Telegram only).
//!
//! Mounted into the `/api/v1` `OpenApiRouter` (see [`super::openapi`]), so
//! every route here sits behind the same web-token gate as the rest of the
//! resource API.
//!
//! ## Red lines honored
//!
//! - **Secrets never echo as plaintext.** The read shape
//!   ([`ImConfigStatus`]) has *no* `bot_token` field at all — plaintext echo
//!   is impossible at the type level, not just by omission at serialize time.
//!   The only secret-derived data returned is a last-4 fingerprint via
//!   `mask_last4`.
//! - **Credentials are hot-applied when a daemon is running.** After writing
//!   the file (0600, via [`patelebot_im::credentials::save`]) each mutating
//!   handler nudges the daemon's IM-reload task (via
//!   [`patelebot_im::gateway::Gateway::request_im_reload`]) to rebuild the global
//!   bot channels from the new creds — no restart needed. The response carries
//!   `reloaded` (`true` = applied live) and `restart_required` (= `!reloaded`,
//!   `true` only on the standalone web path with no daemon gateway, where the
//!   new creds take effect on the next `patelebot start`). Mirrors the per-tenant
//!   path in [`super::users`]`::apply_tenant_im`.
//! - **Validate before persist.** A bad Telegram token is rejected (`400` + the
//!   [`patelebot_im::onboarding::OnboardingError`] `Display` reason) *before* it lands on disk — reusing
//!   the CLI validator (`onboarding::telegram_validate_token_with_base`)
//!   directly in the async handler (no nested runtime).
//! - **No TLS.** The daemon serves plain HTTP; configuring secrets over a
//!   LAN link is plaintext on the wire. The GET response carries a
//!   `transport_warning` so the SPA can surface it.
//!
//! ## Telegram `chat_id` async capture
//!
//! Telegram has no synchronous "who am I bound to" call: the operator must
//! DM the bot and we long-poll `getUpdates` for the first message. That can
//! take tens of seconds, so it is split off the request path:
//!
//! 1. `POST /config/im/telegram/chat-id/start` spawns a background
//!    `tokio::task` running [`telegram_poll_chat_id_with_base`], writes
//!    [`TelegramChatIdPoll::Pending`] into [`AppState::im_poll`], and returns
//!    `{started:true}` immediately.
//! 2. The SPA polls `GET /config/im/telegram/chat-id`, which reports the
//!    current [`TelegramChatIdPoll`] state. On `Captured`, the GET handler
//!    persists the `chat_id` into `credentials.telegram.allowed_chat_ids`
//!    (dedup-append) and returns `{status:"captured", chat_id_last4}`.

use std::sync::Arc;

use axum::{
    extract::State, http::StatusCode, response::IntoResponse, response::Response, Extension, Json,
};
use patelebot_im::credentials::{self, Credentials, TelegramCreds};
use patelebot_im::onboarding::{
    telegram_poll_chat_id_with_base, telegram_validate_token_with_base, TELEGRAM_API_BASE,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use utoipa::ToSchema;

use super::actions::FormOrJson;
use crate::auth::{deny_non_admin, Identity};
use crate::state::{AppState, TelegramChatIdPoll};

/// Total budget (seconds) for the async Telegram `chat_id` capture. The
/// operator DMs the bot during this window; long enough to walk to another
/// device, bounded so a stuck task self-terminates.
const CHAT_ID_POLL_SECONDS: u64 = 90;

/// LAN-plaintext caveat surfaced on the GET so the SPA can warn the
/// operator that creds posted over this link are not TLS-protected.
const TRANSPORT_WARNING: &str =
    "patelebot serves plain HTTP (no TLS). On a LAN link these credentials are sent in cleartext; \
     prefer loopback or a trusted network.";

/// Operator-facing note for a mutating IM-config response, branched on whether
/// the post-write hot-reload nudge landed (see [`nudge_im_reload`]).
fn reload_note(reloaded: bool) -> &'static str {
    if reloaded {
        "Credentials saved and applied live — the IM bot is reloading now with the new \
         credentials. No restart needed."
    } else {
        "Credentials saved. No running daemon to hot-apply them; restart patelebot \
         (`patelebot stop && patelebot start`) for the new IM credentials to take effect."
    }
}

/// Env override for the Telegram Bot API base. Production reads the
/// `onboarding::TELEGRAM_API_BASE` constant; integration tests set this to a
/// localhost mock (mirrors the `PATELEBOT_PI_BIN` test-override pattern — no
/// real Telegram call in `cargo test`). Empty/unset ⇒ the real base.
const TELEGRAM_API_BASE_ENV: &str = "PATELEBOT_TELEGRAM_API_BASE";

/// Resolve the Telegram API base: the [`TELEGRAM_API_BASE_ENV`] override if
/// set + non-empty, else the production constant. `pub(crate)` so the per-tenant
/// IM route (`users::handle_put_me_im`) validates against the same base.
pub(crate) fn telegram_api_base() -> String {
    std::env::var(TELEGRAM_API_BASE_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| TELEGRAM_API_BASE.to_string())
}

// --------------------------------------------------------------------------
// Masking
// --------------------------------------------------------------------------

/// Reduce a secret to a non-reversible fingerprint: the last 4 characters
/// for anything longer than 4, otherwise all-`*` (so a short secret leaks
/// nothing — not even its length beyond "≤4"). Returns `""` for an empty
/// string. This is the ONLY secret-derived value any handler returns.
fn mask_last4(s: &str) -> String {
    let n = s.chars().count();
    if n == 0 {
        String::new()
    } else if n <= 4 {
        "*".repeat(n)
    } else {
        let tail: String = s.chars().skip(n - 4).collect();
        format!("…{tail}")
    }
}

// --------------------------------------------------------------------------
// Read shape (masked) — deliberately NO secret fields
// --------------------------------------------------------------------------

/// Masked Telegram status. Note the absence of any `bot_token` field — the
/// token is never serialized, only its last-4 fingerprint.
#[derive(Debug, Serialize, ToSchema)]
pub struct TelegramStatus {
    /// Always `true` when present (a block exists on disk).
    pub configured: bool,
    /// Last-4 fingerprint of the bot token (`…wxyz`), never the token.
    pub bot_token_last4: String,
    /// How many `chat_id`s are bound (the allowlist length).
    pub chat_id_count: usize,
    /// The bound `chat_id`s themselves (not secrets) — an allowlist PUT
    /// replaces the whole list, so an editor must start from what is saved.
    pub allowed_chat_ids: Vec<String>,
    /// Whether a group chat / channel message must @-mention the bot to be
    /// answered (`false` = every message from an allowed sender is).
    pub require_mention: bool,
}

/// `GET /config/im` response — masked, secret-free.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImConfigStatus {
    /// Present iff a Telegram block exists on disk.
    pub telegram: Option<TelegramStatus>,
    /// Cleartext-on-LAN caveat (no TLS) — for the SPA to surface.
    pub transport_warning: String,
}

// --------------------------------------------------------------------------
// Write shapes (request bodies)
// --------------------------------------------------------------------------

/// `PUT /config/im/telegram` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TelegramConfigForm {
    /// The `@BotFather` token to validate (via `getMe`) and persist.
    pub bot_token: String,
}

// --------------------------------------------------------------------------
// Helpers
// --------------------------------------------------------------------------

/// Load creds from the app's (possibly test-overridden) path. A genuine
/// load failure (parse error / bad mode) returns a human message the caller
/// wraps in a `500` JSON body — never a panic, never a stack leak. (Returns
/// the message rather than a built `Response` so the `Err` variant stays
/// small — `clippy::result_large_err`; the codebase convention is small-Err
/// helpers + `Response` built at the call site, see `actions.rs`.)
fn load_creds(app: &AppState) -> Result<Credentials, String> {
    credentials::load(Some(app.creds_path.as_path())).map_err(|err| {
        tracing::error!(%err, "im_config: credentials load failed");
        format!("could not read credentials: {err}")
    })
}

/// Persist creds to the app's path (0600 enforced by `credentials::save`).
/// Same small-`Err` convention as [`load_creds`].
fn save_creds(app: &AppState, creds: &Credentials) -> Result<(), String> {
    credentials::save(app.creds_path.as_path(), creds).map_err(|err| {
        tracing::error!(%err, "im_config: credentials save failed");
        format!("could not write credentials: {err}")
    })
}

/// Best-effort hot-reload nudge after writing IM creds: ask the daemon to
/// rebuild the global IM bot channels from `credentials.json` *now*, so a new
/// bot token takes effect without a restart. Returns `false` on the standalone
/// web path (no daemon gateway handle) — then the creds apply on the next
/// `patelebot start`. Mirrors the per-tenant nudge in
/// [`super::users`]`::apply_tenant_im`; the underlying signal is non-blocking
/// and coalesces (see [`patelebot_im::gateway::Gateway::request_im_reload`]).
async fn nudge_im_reload(app: &AppState) -> bool {
    match app.gateway.as_ref() {
        Some(gw) => gw.lock().await.request_im_reload(),
        None => false,
    }
}

fn json_400(msg: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

fn json_500(msg: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": msg })),
    )
        .into_response()
}

// --------------------------------------------------------------------------
// GET /config/im — masked read
// --------------------------------------------------------------------------

/// `GET /api/v1/config/im` — masked view of the configured IM credentials.
///
/// Never returns a `bot_token` (the response type has no such field); only
/// the last-4 fingerprint and the (non-secret) chat-id allowlist.
#[utoipa::path(
    get,
    path = "/api/v1/config/im",
    tag = "config",
    responses(
        (status = 200, description = "Masked IM credential status (never echoes secrets)", body = ImConfigStatus),
        (status = 500, description = "Credentials file could not be read"),
    ),
)]
pub(crate) async fn handle_get_im_config(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    // IM credentials are the daemon's single GLOBAL bot config (no per-user
    // bot routing); only the admin/owner may read or change them.
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let creds = match load_creds(&app) {
        Ok(c) => c,
        Err(e) => return json_500(e),
    };
    Json(ImConfigStatus {
        telegram: creds
            .telegram
            .map(|t| telegram_status(&t.bot_token, t.allowed_chat_ids, t.require_mention)),
        transport_warning: TRANSPORT_WARNING.to_string(),
    })
    .into_response()
}

/// The masked per-IM status builder — shared by the owner's global read here
/// and a tenant's own read ([`super::users`]), so both surfaces report the same
/// shape from the one place that knows what is secret.
pub(crate) fn telegram_status(
    bot_token: &str,
    allowed_chat_ids: Vec<String>,
    require_mention: bool,
) -> TelegramStatus {
    TelegramStatus {
        configured: true,
        bot_token_last4: mask_last4(bot_token),
        chat_id_count: allowed_chat_ids.len(),
        allowed_chat_ids,
        require_mention,
    }
}

/// Wrap the per-IM status into the `GET /config/im` / `GET /me/im` body.
pub(crate) fn im_status(telegram: Option<TelegramStatus>) -> ImConfigStatus {
    ImConfigStatus {
        telegram,
        transport_warning: TRANSPORT_WARNING.to_string(),
    }
}

// --------------------------------------------------------------------------
// PUT /config/im/telegram — validate token + persist
// --------------------------------------------------------------------------

/// `PUT /api/v1/config/im/telegram` — validate the bot token (`getMe`) then
/// persist it, preserving any existing `allowed_chat_ids`.
///
/// A bad token is rejected `400` (the `OnboardingError` reason) *before* it
/// touches disk. Success returns `{ok, reloaded, restart_required, bot_username, note}`.
#[utoipa::path(
    put,
    path = "/api/v1/config/im/telegram",
    tag = "config",
    request_body(content = TelegramConfigForm, description = "Telegram bot token (JSON or x-www-form-urlencoded)"),
    responses(
        (status = 200, description = "Validated + persisted; `{ok, reloaded, restart_required, bot_username, note}`", body = serde_json::Value),
        (status = 400, description = "Empty token / token rejected by Telegram getMe"),
        (status = 500, description = "Credentials file read/write failed"),
    ),
)]
pub(crate) async fn handle_put_telegram(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    FormOrJson(form, _mode): FormOrJson<TelegramConfigForm>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let token = form.bot_token.trim();
    if token.is_empty() {
        return json_400("bot_token must not be empty".to_string());
    }

    // Validate against Telegram before persisting (reuse the CLI validator).
    let bot_username = match telegram_validate_token_with_base(token, &telegram_api_base()).await {
        Ok(name) => name,
        Err(err) => return json_400(format!("Telegram token rejected: {err}")),
    };

    // load → merge telegram (preserve existing allowed_chat_ids) → save.
    let mut creds = match load_creds(&app) {
        Ok(c) => c,
        Err(e) => return json_500(e),
    };
    let existing = creds.telegram.take();
    creds.telegram = Some(TelegramCreds {
        bot_token: token.to_string(),
        allowed_chat_ids: existing
            .as_ref()
            .map(|t| t.allowed_chat_ids.clone())
            .unwrap_or_default(),
        // A token change must not reset the group-reply switch.
        require_mention: existing.is_some_and(|t| t.require_mention),
    });
    if let Err(e) = save_creds(&app, &creds) {
        return json_500(e);
    }

    // Hot-apply the new token now: nudge the daemon to rebuild the global IM
    // channels from the creds just written (mirrors `users::apply_tenant_im`).
    let reloaded = nudge_im_reload(&app).await;
    Json(serde_json::json!({
        "ok": true,
        "reloaded": reloaded,
        "restart_required": !reloaded,
        "bot_username": bot_username,
        "note": reload_note(reloaded),
    }))
    .into_response()
}

// --------------------------------------------------------------------------
// POST /config/im/telegram/chat-id/start — kick off async capture
// --------------------------------------------------------------------------

/// `POST /api/v1/config/im/telegram/chat-id/start` — start the background
/// long-poll for the owner's `chat_id`. Returns `{started:true}` at once;
/// the operator then DMs the bot and the SPA polls the GET below.
///
/// Requires a Telegram token already on disk (set via the PUT) — `400` if
/// not, since `getUpdates` needs the token.
#[utoipa::path(
    post,
    path = "/api/v1/config/im/telegram/chat-id/start",
    tag = "config",
    responses(
        (status = 200, description = "Background capture started; `{started:true, poll_seconds}`", body = serde_json::Value),
        (status = 400, description = "No Telegram token configured yet"),
        (status = 500, description = "Credentials file could not be read"),
    ),
)]
pub(crate) async fn handle_telegram_chat_id_start(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let creds = match load_creds(&app) {
        Ok(c) => c,
        Err(e) => return json_500(e),
    };
    let Some(token) = creds.telegram.map(|t| t.bot_token) else {
        return json_400(
            "no Telegram token configured — PUT /config/im/telegram first".to_string(),
        );
    };

    // Reset the slot to Pending, then spawn the poll. The handle is cloned
    // into the task; the GET poller reads the same Arc.
    {
        let mut slot = app.im_poll.lock().await;
        *slot = Some(TelegramChatIdPoll::Pending);
    }
    spawn_chat_id_poll(app.im_poll.clone(), token, telegram_api_base());

    Json(serde_json::json!({
        "started": true,
        "poll_seconds": CHAT_ID_POLL_SECONDS,
    }))
    .into_response()
}

/// Spawn the background `chat_id` poll task. Extracted so tests can drive
/// it against a mock base by setting `api_base`. Writes the terminal
/// [`TelegramChatIdPoll`] state into `slot` on completion.
fn spawn_chat_id_poll(
    slot: Arc<Mutex<Option<TelegramChatIdPoll>>>,
    token: String,
    api_base: String,
) {
    tokio::spawn(async move {
        let result = telegram_poll_chat_id_with_base(&token, &api_base, CHAT_ID_POLL_SECONDS).await;
        let next = match result {
            Ok(chat_id) => TelegramChatIdPoll::Captured(chat_id),
            Err(patelebot_im::onboarding::OnboardingError::NoIncomingMessage { .. }) => {
                TelegramChatIdPoll::Timeout
            }
            Err(err) => TelegramChatIdPoll::Error(format!("{err}")),
        };
        let mut guard = slot.lock().await;
        *guard = Some(next);
    });
}

// --------------------------------------------------------------------------
// GET /config/im/telegram/chat-id — poll capture status (+ persist on hit)
// --------------------------------------------------------------------------

/// `GET /api/v1/config/im/telegram/chat-id` — report the async capture
/// state. On `captured`, persist the `chat_id` into
/// `credentials.telegram.allowed_chat_ids` (dedup-append) and return its
/// last-4 fingerprint.
#[utoipa::path(
    get,
    path = "/api/v1/config/im/telegram/chat-id",
    tag = "config",
    responses(
        (status = 200, description = "`{status: pending|captured|timeout|error, chat_id_last4?, error?}`", body = serde_json::Value),
        (status = 500, description = "Credentials file read/write failed during persist"),
    ),
)]
pub(crate) async fn handle_telegram_chat_id_poll(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    // Snapshot the slot, then drop the lock before any disk IO.
    let state = { app.im_poll.lock().await.clone() };
    match state {
        None => Json(serde_json::json!({ "status": "idle" })).into_response(),
        Some(TelegramChatIdPoll::Pending) => {
            Json(serde_json::json!({ "status": "pending" })).into_response()
        }
        Some(TelegramChatIdPoll::Timeout) => {
            Json(serde_json::json!({ "status": "timeout" })).into_response()
        }
        Some(TelegramChatIdPoll::Error(msg)) => {
            Json(serde_json::json!({ "status": "error", "error": msg })).into_response()
        }
        Some(TelegramChatIdPoll::Captured(chat_id)) => {
            // Persist into the allowlist (dedup-append), idempotently — a
            // repeated GET after capture must not duplicate the id.
            let chat_id_str = chat_id.to_string();
            let mut creds = match load_creds(&app) {
                Ok(c) => c,
                Err(e) => return json_500(e),
            };
            match creds.telegram.as_mut() {
                Some(t) => {
                    if !t.allowed_chat_ids.contains(&chat_id_str) {
                        t.allowed_chat_ids.push(chat_id_str.clone());
                        if let Err(e) = save_creds(&app, &creds) {
                            return json_500(e);
                        }
                    }
                }
                None => {
                    // Token was cleared between start + capture — record the
                    // id anyway so the operator's PUT can pick it up. Without
                    // a token block we cannot persist, so report the capture
                    // but flag that no token is configured.
                    return Json(serde_json::json!({
                        "status": "captured",
                        "chat_id_last4": mask_last4(&chat_id_str),
                        "warning": "captured but no Telegram token on disk — set the token first",
                    }))
                    .into_response();
                }
            }
            // Hot-apply: the allowlist just changed, so rebuild channels now.
            let reloaded = nudge_im_reload(&app).await;
            Json(serde_json::json!({
                "status": "captured",
                "chat_id_last4": mask_last4(&chat_id_str),
                "reloaded": reloaded,
                "restart_required": !reloaded,
                "note": reload_note(reloaded),
            }))
            .into_response()
        }
    }
}

// --------------------------------------------------------------------------
// PUT /config/im/{platform}/require-mention — the group-reply switch
// --------------------------------------------------------------------------

/// The IMs that carry the `require_mention` switch — ONE list for the owner's
/// and the tenants' endpoints, so a new IM is one entry and a typo is one
/// `400`, never a silent no-op.
pub(crate) const REQUIRE_MENTION_PLATFORMS: [&str; 1] = ["telegram"];

/// `PUT /config/im/{platform}/require-mention` body (and the tenant twin).
#[derive(Debug, Deserialize, ToSchema)]
pub struct RequireMentionForm {
    /// `true` = in a group chat / channel the bot answers only messages that
    /// @-mention it (DMs always). `false` (the default) = it answers every
    /// message from an allowed sender.
    pub require_mention: bool,
}

/// The unknown-platform `400` shared by both require-mention endpoints.
pub(crate) fn unknown_platform_400(platform: &str) -> Response {
    json_400(format!(
        "unknown IM platform `{platform}` (expected one of: {})",
        REQUIRE_MENTION_PLATFORMS.join(", ")
    ))
}

/// `PUT /api/v1/config/im/{platform}/require-mention` — flip the group-reply
/// switch of one configured IM bot. Takes the flag alone: the token is
/// write-only, so toggling a reply rule must not mean re-entering it.
#[utoipa::path(
    put,
    path = "/api/v1/config/im/{platform}/require-mention",
    tag = "config",
    params(("platform" = String, Path, description = "telegram")),
    request_body(content = RequireMentionForm, description = "The desired switch value"),
    responses(
        (status = 200, description = "Saved; `{ok, platform, require_mention, reloaded, restart_required, note}`", body = serde_json::Value),
        (status = 400, description = "Unknown platform / that IM is not configured yet"),
        (status = 403, description = "Not an admin"),
        (status = 500, description = "Credentials file read/write failed"),
    ),
)]
pub(crate) async fn handle_put_require_mention(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    axum::extract::Path(platform): axum::extract::Path<String>,
    Json(form): Json<RequireMentionForm>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    let mut creds = match load_creds(&app) {
        Ok(c) => c,
        Err(e) => return json_500(e),
    };
    let slot = match platform.as_str() {
        "telegram" => creds.telegram.as_mut().map(|c| &mut c.require_mention),
        _ => return unknown_platform_400(&platform),
    };
    let Some(slot) = slot else {
        return json_400(format!(
            "no {platform} bot configured; save its credentials first"
        ));
    };
    *slot = form.require_mention;
    if let Err(e) = save_creds(&app, &creds) {
        return json_500(e);
    }
    let reloaded = nudge_im_reload(&app).await;
    Json(serde_json::json!({
        "ok": true,
        "platform": platform,
        "require_mention": form.require_mention,
        "reloaded": reloaded,
        "restart_required": !reloaded,
        "note": reload_note(reloaded),
    }))
    .into_response()
}

// --------------------------------------------------------------------------
// Test-only seam: drive the async poll against a mock base
// --------------------------------------------------------------------------

/// Test seam — spawn the `chat_id` poll against an arbitrary `api_base`
/// (a localhost mock), reusing the exact production task body. Not
/// `#[cfg(test)]` because `patelebot-web` integration tests are a separate
/// crate. Mirrors [`AppState::with_creds_path`]'s rationale.
#[doc(hidden)]
pub fn spawn_chat_id_poll_for_test(
    slot: Arc<Mutex<Option<TelegramChatIdPoll>>>,
    token: String,
    api_base: String,
) {
    spawn_chat_id_poll(slot, token, api_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_last4_hides_long_secret() {
        // A realistic Telegram token: only the last 4 chars survive.
        let masked = mask_last4("123456:ABCDEF_ghijklmnop");
        assert_eq!(masked, "…mnop");
        assert!(!masked.contains("ABCDEF"), "must not leak the body");
        assert!(!masked.contains("123456"), "must not leak the prefix");
    }

    #[test]
    fn mask_last4_short_is_all_stars() {
        assert_eq!(mask_last4("ab"), "**");
        assert_eq!(mask_last4("abcd"), "****");
        assert_eq!(mask_last4(""), "");
    }

    #[test]
    fn telegram_status_serializes_without_token_field() {
        // Type-level guarantee check: the serialized JSON has no key that
        // could carry the raw token.
        let s = TelegramStatus {
            configured: true,
            bot_token_last4: "…wxyz".into(),
            chat_id_count: 1,
            allowed_chat_ids: vec!["42".into()],
            require_mention: false,
        };
        let v = serde_json::to_value(&s).unwrap();
        assert!(v.get("bot_token").is_none(), "no bot_token key");
        assert!(v.get("bot_token_last4").is_some());
    }
}
