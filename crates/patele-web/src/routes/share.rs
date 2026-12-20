//! Read-only public chat sharing.
//!
//! A chat (gateway session) can be published as a static, login-free page at
//! `/share/{share_id}`:
//!
//! - **Ids** are short and easy to dictate: generated ids are 6 chars from a
//!   30-char alphabet that drops the easy-to-confuse `0 1 4 i l o`
//!   ([`SHARE_ID_ALPHABET`]); owners may also set a custom id from the same
//!   alphabet (4–32 chars).
//! - **Registry**: `<state>/shares.json` maps share id → `{sid, project_dir,
//!   title, created_at, created_by}`. One active share per session; setting a
//!   custom id re-keys that share (the old link stops working). Deleting the
//!   session drops its share (see [`remove_shares_for_sid`]); renaming the
//!   session refreshes the stored title ([`retitle_shares_for_sid`]).
//! - **Content**: a turn's user prompt + assistant reply text (`turns.jsonl`).
//!   Deliberately NOT the transcript's tool-call summaries, step records,
//!   token usage or status — the shared page is the article, nothing else.
//! - **Auth**: the session-scoped `GET/POST/DELETE /api/v1/sessions/{sid}/share`
//!   routes ride the normal auth + project-ACL gate (`gate_sid`). The public
//!   `GET /share/{id}` page is mounted OUTSIDE the auth layer (it is reached
//!   by people without an account) and leaks nothing beyond the shared text:
//!   no project path, no sid, no secrets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    extract::{Path as AxPath, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use chrono::Utc;
use patele_harness::execution::session_meta::read_session_meta;
use patele_harness::execution::turns_mirror::{
    chat_dir, read_all_turns, AttachmentRef, AttachmentRefKind, TurnRecord,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::state::AppState;

/// Alphabet for share ids: digits 2-9 without `4` and lowercase letters
/// without `i`, `l`, `o`. Excluded: `0 1 4 i l o` (all look-alikes when typed
/// from a screen or read over the phone).
pub const SHARE_ID_ALPHABET: &[u8] = b"2356789abcdefghjkmnpqrstuvwxyz";
/// Length of a generated share id.
pub const SHARE_ID_LEN: usize = 6;
/// Bounds for an owner-chosen custom share id (same alphabet).
pub const CUSTOM_SHARE_ID_MIN: usize = 4;
pub const CUSTOM_SHARE_ID_MAX: usize = 32;

/// Serialises every read-modify-write of `shares.json` in this process. The
/// registry only changes on explicit share/unshare/rename/delete actions, so a
/// single lock is plenty.
static SHARE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Fallback entropy for the (astronomically unlikely) case where random
/// generation keeps landing on taken ids.
static SHARE_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// One published chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRecord {
    pub id: String,
    pub sid: String,
    /// Absolute path of the project working tree holding `.patele/chat/<sid>/`.
    pub project_dir: String,
    pub title: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ShareRegistry {
    #[serde(default)]
    shares: BTreeMap<String, ShareRecord>,
}

impl ShareRegistry {
    fn share_of_sid(&self, sid: &str) -> Option<&ShareRecord> {
        self.shares.values().find(|record| record.sid == sid)
    }
}

fn registry_path(paths: &patele_core::PatelePaths) -> PathBuf {
    paths.state_dir().join("shares.json")
}

fn load_registry(path: &Path) -> ShareRegistry {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(_) => return ShareRegistry::default(),
    };
    serde_json::from_slice(&raw).unwrap_or_else(|err| {
        tracing::warn!(path = %path.display(), %err, "shares.json unreadable; treating as empty");
        ShareRegistry::default()
    })
}

fn save_registry(path: &Path, registry: &ShareRegistry) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(registry).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Whether `ch` may appear in a share id.
pub fn is_share_id_char(ch: char) -> bool {
    ch.is_ascii() && SHARE_ID_ALPHABET.contains(&(ch as u8))
}

/// Validate + normalise an owner-supplied custom share id (trim, lowercase,
/// alphabet-only, length bounds).
pub fn normalize_custom_share_id(raw: &str) -> Result<String, String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() < CUSTOM_SHARE_ID_MIN || id.len() > CUSTOM_SHARE_ID_MAX {
        return Err(format!(
            "分享 ID 长度需为 {CUSTOM_SHARE_ID_MIN}–{CUSTOM_SHARE_ID_MAX} 个字符"
        ));
    }
    if let Some(bad) = id.chars().find(|ch| !is_share_id_char(*ch)) {
        return Err(format!(
            "分享 ID 不能包含 `{bad}`：只允许小写字母与数字，且不含 0、1、4、i、l、o"
        ));
    }
    Ok(id)
}

/// Draw a fresh generated id, avoiding anything `taken` reports as in use.
pub fn generate_share_id(taken: impl Fn(&str) -> bool) -> String {
    let mut rng = rand::thread_rng();
    for _ in 0..128 {
        let id: String = (0..SHARE_ID_LEN)
            .map(|_| SHARE_ID_ALPHABET[rng.gen_range(0..SHARE_ID_ALPHABET.len())] as char)
            .collect();
        if !taken(&id) {
            return id;
        }
    }
    // Practically unreachable (30^6 ≈ 729M ids): mix a counter with the clock
    // until a free slot shows up, so the caller always gets a usable id.
    loop {
        let n = SHARE_FALLBACK.fetch_add(1, Ordering::Relaxed);
        let mut state = (Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64)
            .wrapping_mul(6364136223846793005)
            .wrapping_add(n.wrapping_mul(1442695040888963407));
        let id: String = (0..SHARE_ID_LEN)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                SHARE_ID_ALPHABET[((state >> 33) as usize) % SHARE_ID_ALPHABET.len()] as char
            })
            .collect();
        if !taken(&id) {
            return id;
        }
    }
}

/// Wire shape shared by GET/POST `/sessions/{sid}/share`.
fn share_payload(sid: &str, record: Option<&ShareRecord>) -> serde_json::Value {
    match record {
        Some(record) => json!({
            "sid": sid,
            "shared": true,
            "share_id": record.id,
            "path": format!("/share/{}", record.id),
            "title": record.title,
            "created_at": record.created_at,
        }),
        None => json!({
            "sid": sid,
            "shared": false,
            "share_id": null,
            "path": null,
        }),
    }
}

struct ResolvedSession {
    project_dir: PathBuf,
    title: String,
}

/// Why a share endpoint could not resolve the target session.
enum ResolveFailure {
    NoGateway,
    UnknownSession,
}

impl ResolveFailure {
    fn into_response(self, sid: &str) -> Response {
        match self {
            ResolveFailure::NoGateway => super::sessions_api::no_gateway(),
            ResolveFailure::UnknownSession => super::sessions_api::unknown_session(sid),
        }
    }
}

/// Resolve a session the share endpoints act on: its project working dir and
/// display title. Live or history sessions both work (`session_resolve_any`).
async fn resolve_for_share(app: &AppState, sid: &str) -> Result<ResolvedSession, ResolveFailure> {
    let Some(gw) = app.gateway.as_ref() else {
        return Err(ResolveFailure::NoGateway);
    };
    let resolved = {
        let guard = patele_im::latency::gateway_lock(gw, "web.share.resolve").await;
        guard.session_resolve_any(sid)
    };
    let Some(resolved) = resolved else {
        return Err(ResolveFailure::UnknownSession);
    };
    let title = read_session_meta(&resolved.project_dir, &resolved.sid)
        .ok()
        .and_then(|meta| meta.title)
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "未命名会话".to_string());
    Ok(ResolvedSession {
        project_dir: resolved.project_dir,
        title,
    })
}

/// `GET /api/v1/sessions/{sid}/share`
///
/// 200 `{sid, shared, share_id, path?, title?, created_at?}` — whether this
/// chat is currently shared and, if so, its public link (`path` is
/// origin-relative: `/share/<id>`). 404 unknown/inaccessible session. 503 no
/// gateway.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/share",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Share state `{sid, shared, share_id, path, title, created_at}`", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_get_session_share(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    AxPath(sid): AxPath<String>,
) -> Response {
    if let Some(deny) = super::sessions_api::gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    if let Err(failure) = resolve_for_share(&app, &sid).await {
        return failure.into_response(&sid);
    }
    let registry = load_registry(&registry_path(&app.paths));
    let record = registry.share_of_sid(&sid);
    Json(share_payload(&sid, record)).into_response()
}

/// `POST /api/v1/sessions/{sid}/share` request body. `share_id: null`/omitted
/// = create the share if needed (keeping the existing id) or set a custom id.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ShareRequest {
    /// Optional custom id (4–32 chars from the share alphabet: lowercase
    /// letters/digits without `0 1 4 i l o`). Setting it re-points the chat's
    /// share to this id; the previous link stops working.
    #[serde(default)]
    pub share_id: Option<String>,
}

/// `POST /api/v1/sessions/{sid}/share`
///
/// Publish (or re-key) the chat's read-only public page. Idempotent when the
/// chat is already shared and no `share_id` is given. 200 with the same shape
/// as GET. 400 invalid custom id. 409 custom id already used by another chat.
/// 404 unknown session. 503 no gateway.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/share",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    request_body = ShareRequest,
    responses(
        (status = 200, description = "Share created/updated `{sid, shared:true, share_id, path, title, created_at}`", body = serde_json::Value),
        (status = 400, description = "Invalid custom share id"),
        (status = 404, description = "Unknown session"),
        (status = 409, description = "Share id already in use"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_post_session_share(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    AxPath(sid): AxPath<String>,
    body: Option<Json<ShareRequest>>,
) -> Response {
    if let Some(deny) = super::sessions_api::gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let resolved = match resolve_for_share(&app, &sid).await {
        Ok(resolved) => resolved,
        Err(failure) => return failure.into_response(&sid),
    };
    let requested = body.and_then(|Json(req)| req.share_id);
    let custom = match requested {
        Some(raw) => match normalize_custom_share_id(&raw) {
            Ok(id) => Some(id),
            Err(message) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response();
            }
        },
        None => None,
    };

    let project_dir = resolved.project_dir.to_string_lossy().into_owned();
    let _guard = SHARE_LOCK.lock().await;
    let path = registry_path(&app.paths);
    let mut registry = load_registry(&path);

    match custom {
        Some(id) => {
            if let Some(existing) = registry.shares.get(&id) {
                if existing.sid != sid {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({"error": format!("分享 ID `{id}` 已被其他会话使用")})),
                    )
                        .into_response();
                }
            }
            let created_at = registry
                .shares
                .get(&id)
                .map(|record| record.created_at.clone())
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            // One share per session: re-keying drops any previous id.
            registry.shares.retain(|_, record| record.sid != sid);
            let record = ShareRecord {
                id: id.clone(),
                sid: sid.clone(),
                project_dir,
                title: resolved.title.clone(),
                created_at,
                created_by: Some(identity.id.clone()),
            };
            registry.shares.insert(id, record);
        }
        None => {
            if let Some(existing) = registry.share_of_sid(&sid).cloned() {
                // Refresh the stored title so a stale share still reads right.
                if existing.title != resolved.title || existing.project_dir != project_dir {
                    let updated = ShareRecord {
                        title: resolved.title.clone(),
                        project_dir: project_dir.clone(),
                        ..existing.clone()
                    };
                    registry.shares.insert(existing.id.clone(), updated);
                }
            } else {
                let id = generate_share_id(|candidate| registry.shares.contains_key(candidate));
                let record = ShareRecord {
                    id: id.clone(),
                    sid: sid.clone(),
                    project_dir,
                    title: resolved.title.clone(),
                    created_at: Utc::now().to_rfc3339(),
                    created_by: Some(identity.id.clone()),
                };
                registry.shares.insert(id, record);
            }
        }
    }

    if let Err(err) = save_registry(&path, &registry) {
        tracing::warn!(%sid, %err, "saving shares.json failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("保存分享记录失败: {err}")})),
        )
            .into_response();
    }
    let record = registry.share_of_sid(&sid);
    Json(share_payload(&sid, record)).into_response()
}

/// `DELETE /api/v1/sessions/{sid}/share`
///
/// Revoke the chat's public page. Idempotent: 200 even when it was not shared
/// (`removed` says whether a link was actually removed). 404 unknown session.
/// 503 no gateway.
#[utoipa::path(
    delete,
    path = "/api/v1/sessions/{sid}/share",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Share revoked `{sid, shared:false, removed}`", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_delete_session_share(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    AxPath(sid): AxPath<String>,
) -> Response {
    if let Some(deny) = super::sessions_api::gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    if let Err(failure) = resolve_for_share(&app, &sid).await {
        return failure.into_response(&sid);
    }
    let removed = remove_shares_for_sid(&app, &sid).await;
    Json(json!({"sid": sid, "shared": false, "removed": removed})).into_response()
}

/// Drop every share pointing at `sid` (session deleted). Returns whether a
/// record was removed.
pub(crate) async fn remove_shares_for_sid(app: &AppState, sid: &str) -> bool {
    let _guard = SHARE_LOCK.lock().await;
    let path = registry_path(&app.paths);
    let mut registry = load_registry(&path);
    let before = registry.shares.len();
    registry.shares.retain(|_, record| record.sid != sid);
    if registry.shares.len() == before {
        return false;
    }
    if let Err(err) = save_registry(&path, &registry) {
        tracing::warn!(%sid, %err, "saving shares.json failed");
    }
    true
}

/// Keep a shared chat's stored title in step with a rename.
pub(crate) async fn retitle_shares_for_sid(app: &AppState, sid: &str, title: &str) {
    let _guard = SHARE_LOCK.lock().await;
    let path = registry_path(&app.paths);
    let mut registry = load_registry(&path);
    let mut changed = false;
    for record in registry.shares.values_mut() {
        if record.sid == sid && record.title != title {
            record.title = title.to_string();
            changed = true;
        }
    }
    if changed {
        if let Err(err) = save_registry(&path, &registry) {
            tracing::warn!(%sid, %err, "saving shares.json failed");
        }
    }
}

// ── public page ──────────────────────────────────────────────────────────────

/// Routes reachable WITHOUT a login: the shared reading page + its media
/// (`/share/{id}/media/{name}`). Merged outside `auth_layer` in
/// `lib::router_with_state`.
pub fn public_router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/share/{id}", axum::routing::get(handle_public_share))
        .route(
            "/share/{id}/media/{name}",
            axum::routing::get(handle_public_share_media),
        )
}

fn html_security_headers() -> [(header::HeaderName, HeaderValue); 5] {
    [
        (
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; media-src 'self'; base-uri 'none'; form-action 'none'",
            ),
        ),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        ),
    ]
}

fn html_response(status: StatusCode, html: String) -> Response {
    let mut response = (status, html).into_response();
    for (name, value) in html_security_headers() {
        response.headers_mut().insert(name, value);
    }
    response
}

fn not_found_page() -> Response {
    let html = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"robots\" content=\"noindex, nofollow\"><title>分享不存在 · patele</title>\
<style>{BASE_CSS}.empty{{margin:18vh auto;text-align:center}}.empty h1{{font-size:20px;margin:0 0 8px}}.empty p{{color:var(--muted);margin:0;font-size:14px}}</style>\
</head><body><main class=\"page\"><div class=\"empty\"><h1>分享不存在或已取消</h1>\
<p>这个分享链接已失效。</p></div></main></body></html>"
    );
    html_response(StatusCode::NOT_FOUND, html)
}

/// `GET /share/{id}` (no auth) — render the shared conversation as a static,
/// script-free HTML page. 404 page for unknown/revoked ids or a session whose
/// chat directory no longer exists.
async fn handle_public_share(State(app): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > CUSTOM_SHARE_ID_MAX || !id.chars().all(is_share_id_char) {
        return not_found_page();
    }
    let registry = load_registry(&registry_path(&app.paths));
    let Some(record) = registry.shares.get(&id).cloned() else {
        return not_found_page();
    };
    let project_dir = PathBuf::from(&record.project_dir);
    if !chat_dir(&project_dir, &record.sid).is_dir() {
        return not_found_page();
    }
    if let Ok(meta) = read_session_meta(&project_dir, &record.sid) {
        patele_im::gateway::ensure_adopted_turns(&project_dir, &record.sid, &meta);
    }
    let turns = read_all_turns(&project_dir, &record.sid).unwrap_or_default();
    html_response(StatusCode::OK, render_share_page(&record, &turns))
}

/// `GET /share/{id}/media/{name}` (no auth) — stream one attachment that
/// belongs to the shared chat, with single HTTP `Range` support so video and
/// audio players can seek. Reachable only while the share exists AND the
/// attachment is referenced by one of the shared chat's turns (this is not a
/// general window onto the project's uploads directory). Browser-safe media
/// is served inline; anything else downloads.
async fn handle_public_share_media(
    State(app): State<AppState>,
    AxPath((id, name)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let missing = || (StatusCode::NOT_FOUND, "not found").into_response();
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > CUSTOM_SHARE_ID_MAX || !id.chars().all(is_share_id_char) {
        return missing();
    }
    let registry = load_registry(&registry_path(&app.paths));
    let Some(record) = registry.shares.get(&id).cloned() else {
        return missing();
    };
    let project_dir = PathBuf::from(&record.project_dir);
    if !chat_dir(&project_dir, &record.sid).is_dir() {
        return missing();
    }
    let turns = read_all_turns(&project_dir, &record.sid).unwrap_or_default();
    let referenced = turns
        .iter()
        .flat_map(|turn| turn.attachments.iter())
        .any(|attachment| attachment.id == name);
    if !referenced {
        return missing();
    }
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return missing();
    }
    let candidate = patele_im::transport::project_uploads_dir(&project_dir).join(&name);
    let path = match super::uploads::canonical_project_upload(&project_dir, &candidate) {
        Ok(path) => path,
        Err(_) => return missing(),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    // Revoking a share must stop media immediately — never let a browser or
    // proxy replay it from cache after the link is gone.
    crate::routes::media::serve_file(
        &path,
        crate::routes::media::inline_media_content_type(&path),
        range,
        "no-store",
    )
    .await
}

/// Escape text for HTML element content / attributes.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

const BASE_CSS: &str = ":root{color-scheme:light dark;--bg:#fbfbfa;--card:#f3f3f1;--text:#1f2328;--muted:#6b7280;--border:#e5e7eb}\
@media (prefers-color-scheme:dark){:root{--bg:#111214;--card:#1b1d21;--text:#e6e6e6;--muted:#9aa0a6;--border:#2a2d33}}\
*{box-sizing:border-box}html,body{margin:0;padding:0;background:var(--bg);color:var(--text)}\
body{font:16px/1.7 -apple-system,BlinkMacSystemFont,\"Segoe UI\",\"PingFang SC\",\"Hiragino Sans GB\",\"Microsoft YaHei\",sans-serif}\
.page{max-width:820px;margin:0 auto;padding:40px 20px 72px}\
.head{margin-bottom:28px;padding-bottom:18px;border-bottom:1px solid var(--border)}\
.head h1{margin:0 0 8px;font-size:24px;line-height:1.35;font-weight:650;word-break:break-word}\
.head .meta{margin:0;color:var(--muted);font-size:13px}\
.chat{display:flex;flex-direction:column;gap:20px}\
.msg .who{font-size:12px;font-weight:600;color:var(--muted);margin-bottom:6px;letter-spacing:.02em}\
.msg .body{white-space:pre-wrap;word-break:break-word;overflow-wrap:anywhere}\
.msg.assistant .body{font-size:15.5px}\
.msg.user{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:14px 16px}\
.msg.user .body{font-size:15.5px}\
.foot{margin-top:44px;padding-top:16px;border-top:1px solid var(--border);color:var(--muted);font-size:12px}\
.card{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:24px;text-align:center}\
.atts{display:flex;flex-direction:column;gap:12px;margin-top:12px}\
.att{margin:0;display:flex;flex-direction:column;gap:6px}\
.att figcaption{font-size:12px;color:var(--muted);word-break:break-all}\
.att video{display:block;width:100%;max-height:520px;border-radius:10px;background:#000}\
.att audio{width:100%}\
.att-image{display:inline-block;max-width:100%}\
.att-image img{display:block;max-width:100%;max-height:520px;border:1px solid var(--border);border-radius:10px;background:var(--card);object-fit:contain}\
.att-file{display:inline-flex;align-items:center;gap:8px;padding:10px 12px;border:1px solid var(--border);border-radius:10px;background:var(--card);color:var(--text);text-decoration:none;font-size:14px;word-break:break-all}\
.att-file span{color:var(--muted);font-size:12px;white-space:nowrap}";

/// Percent-encode one path segment for a same-origin media URL.
fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn human_size(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    }
}

/// Render one turn's attachments for the share page: images inline, audio and
/// video as native players (same-origin `/share/{id}/media/...`), anything
/// else as a download link. Only the attachment id is ever put into the URL —
/// never a filesystem path or external host.
fn render_share_attachments(share_id: &str, attachments: &[AttachmentRef]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut out = String::from("<div class=\"atts\">");
    for attachment in attachments {
        let url = format!(
            "/share/{}/media/{}",
            share_id,
            percent_encode_segment(&attachment.id)
        );
        let name = escape_html(&attachment.name);
        let size = human_size(attachment.size);
        let is_image_ref = attachment.kind == AttachmentRefKind::Image;
        let content_type = crate::routes::media::inline_media_content_type(Path::new(
            &attachment.id,
        ))
        .or_else(|| crate::routes::media::inline_media_content_type(Path::new(&attachment.name)));
        match content_type {
            Some(ct) if ct.starts_with("image/") || is_image_ref => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name} · {size}</figcaption>\
                     <a class=\"att-image\" href=\"{url}\" target=\"_blank\" rel=\"noopener\">\
                     <img loading=\"lazy\" src=\"{url}\" alt=\"{name}\"></a></figure>"
                ));
            }
            Some(ct) if ct.starts_with("audio/") => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name} · {size}</figcaption>\
                     <audio controls preload=\"metadata\" src=\"{url}\"></audio></figure>"
                ));
            }
            Some(ct) if ct.starts_with("video/") => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name} · {size}</figcaption>\
                     <video controls playsinline preload=\"metadata\" src=\"{url}\"></video></figure>"
                ));
            }
            _ => {
                out.push_str(&format!(
                    "<a class=\"att-file\" href=\"{url}\" download=\"{name}\">📎 {name} <span>{size}</span></a>"
                ));
            }
        }
    }
    out.push_str("</div>");
    out
}

/// Render the shared page for one chat. Pure (registry record + turns in,
/// HTML out) so it is unit-testable: only user/assistant text and attachment
/// media/links are emitted — tool calls, thinking/step records, status, usage
/// and errors are dropped.
pub fn render_share_page(record: &ShareRecord, turns: &[TurnRecord]) -> String {
    let mut messages = String::new();
    let mut count = 0usize;
    for turn in turns {
        let user = turn.user.trim();
        if !user.is_empty() {
            messages.push_str(
                "<article class=\"msg user\"><div class=\"who\">你</div><div class=\"body\">",
            );
            messages.push_str(&escape_html(user));
            messages.push_str("</div></article>\n");
            count += 1;
        }
        let assistant = turn.assistant.trim();
        if !assistant.is_empty() || !turn.attachments.is_empty() {
            messages.push_str("<article class=\"msg assistant\"><div class=\"who\">助手</div>");
            if !assistant.is_empty() {
                messages.push_str("<div class=\"body\">");
                messages.push_str(&escape_html(assistant));
                messages.push_str("</div>");
            }
            messages.push_str(&render_share_attachments(&record.id, &turn.attachments));
            messages.push_str("</article>\n");
            count += 1;
        }
    }
    let title = if record.title.trim().is_empty() {
        "对话分享"
    } else {
        record.title.trim()
    };
    let date = record.created_at.get(..10).unwrap_or(&record.created_at);
    let body = if count == 0 {
        "<div class=\"card\">这个会话还没有可分享的对话内容。</div>".to_string()
    } else {
        format!("<section class=\"chat\">\n{messages}</section>")
    };
    format!(
        "<!doctype html>\n<html lang=\"zh-CN\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<meta name=\"robots\" content=\"noindex, nofollow\">\n\
<title>{title} · patele 分享</title>\n<style>{BASE_CSS}</style>\n</head>\n<body>\n\
<main class=\"page\">\n<header class=\"head\">\n<h1>{title}</h1>\n\
<p class=\"meta\">{count} 条消息 · 分享于 {date}</p>\n</header>\n{body}\n\
<footer class=\"foot\">由 patele 分享 · 只读页面，仅包含对话正文与媒体文件（不含思考过程与工具调用）</footer>\n\
</main>\n</body>\n</html>\n",
        title = escape_html(title),
        count = count,
        date = escape_html(date),
        body = body,
        BASE_CSS = BASE_CSS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> ShareRecord {
        ShareRecord {
            id: "ab23cd".into(),
            sid: "s1".into(),
            project_dir: "/tmp/project".into(),
            title: "修复登录 <bug> & 测试".into(),
            created_at: "2026-12-20T08:00:00Z".into(),
            created_by: Some("admin".into()),
        }
    }

    fn turn(user: &str, assistant: &str) -> TurnRecord {
        TurnRecord {
            turn_id: "t1".into(),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: Utc::now(),
            vendor: "pi".into(),
            role: "cto".into(),
            user: user.into(),
            assistant: assistant.into(),
            conclusion: None,
            usage: json!({"input_tokens": 100}),
            status: None,
            tool_calls: vec![patele_harness::execution::turns_mirror::ToolCallSummary {
                name: "bash".into(),
                summary: Some("SECRET_TOOL_SUMMARY".into()),
            }],
            attachments: Vec::new(),
            outcome: Some("failed".into()),
            error_kind: Some("transport".into()),
            error: Some("SECRET_ERROR_TEXT".into()),
        }
    }

    #[test]
    fn alphabet_drops_the_confusable_characters() {
        for forbidden in ['0', '1', '4', 'i', 'l', 'o'] {
            assert!(
                !is_share_id_char(forbidden),
                "{forbidden} must not be a share id character"
            );
        }
        for allowed in ['2', '3', '5', '6', '7', '8', '9', 'a', 'k', 'z'] {
            assert!(is_share_id_char(allowed), "{allowed} should be allowed");
        }
        assert_eq!(SHARE_ID_ALPHABET.len(), 30);
        assert!(!SHARE_ID_ALPHABET.contains(&b'0'));
        assert!(!SHARE_ID_ALPHABET.contains(&b'1'));
        assert!(!SHARE_ID_ALPHABET.contains(&b'4'));
        assert!(!SHARE_ID_ALPHABET
            .iter()
            .any(|c| matches!(c, b'i' | b'l' | b'o')));
    }

    #[test]
    fn generated_ids_are_six_safe_chars_and_skip_taken_ones() {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..200 {
            let id = generate_share_id(|candidate| seen.contains(candidate));
            assert_eq!(id.len(), SHARE_ID_LEN);
            assert!(id.chars().all(is_share_id_char), "{id}");
            assert!(seen.insert(id), "generator repeated an id");
        }
        // A taken id is skipped (the predicate is honoured).
        let taken = generate_share_id(|_| false);
        assert_eq!(taken.len(), SHARE_ID_LEN);
    }

    #[test]
    fn custom_ids_are_normalised_and_validated() {
        assert_eq!(normalize_custom_share_id(" Ab23cd ").unwrap(), "ab23cd");
        assert!(normalize_custom_share_id("ab0")
            .unwrap_err()
            .contains("长度"));
        assert!(normalize_custom_share_id("abc0").unwrap_err().contains('0'));
        assert!(normalize_custom_share_id("abc1").unwrap_err().contains('1'));
        assert!(normalize_custom_share_id("abcd4")
            .unwrap_err()
            .contains('4'));
        assert!(normalize_custom_share_id("abci5")
            .unwrap_err()
            .contains('i'));
        assert!(normalize_custom_share_id("abc-l")
            .unwrap_err()
            .contains('-'));
        assert!(normalize_custom_share_id(&"a".repeat(33))
            .unwrap_err()
            .contains("长度"));
        assert!(normalize_custom_share_id("abcd").is_ok());
    }

    #[test]
    fn rendered_page_carries_only_the_article_text() {
        let html = render_share_page(
            &record(),
            &[
                turn("你好 <world>", "**回复** & 更多"),
                turn("", "只有回复"),
            ],
        );
        // The article text, escaped.
        assert!(html.contains("你好 &lt;world&gt;"));
        assert!(html.contains("**回复** &amp; 更多"));
        assert!(html.contains("只有回复"));
        assert!(html.contains("3 条消息"));
        assert!(html.contains("修复登录 &lt;bug&gt; &amp; 测试"));
        // Tool calls, thinking/step data, status/usage, errors are NOT part of
        // the shared article.
        assert!(!html.contains("SECRET_TOOL_SUMMARY"));
        assert!(!html.contains("SECRET_ERROR_TEXT"));
        assert!(!html.contains("input_tokens"));
        assert!(!html.contains("bash"));
        // The sid and project path never reach the page.
        assert!(!html.contains("/tmp/project"));
        // Self-contained: no scripts, no external hosts.
        assert!(!html.contains("<script"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn shared_page_renders_images_players_and_file_links_from_attachments() {
        let mut t = turn("看下这个", "好的");
        t.attachments = vec![
            AttachmentRef {
                id: "1780-photo.png".into(),
                name: "照片 <1>.png".into(),
                kind: AttachmentRefKind::Image,
                size: 2048,
            },
            AttachmentRef {
                id: "1781-clip.mp4".into(),
                name: "演示 clip.mp4".into(),
                kind: AttachmentRefKind::File,
                size: 3 * 1024 * 1024,
            },
            AttachmentRef {
                id: "1782-voice.mp3".into(),
                name: "语音.mp3".into(),
                kind: AttachmentRefKind::File,
                size: 512,
            },
            AttachmentRef {
                id: "1783-notes.pdf".into(),
                name: "notes.pdf".into(),
                kind: AttachmentRefKind::File,
                size: 100,
            },
        ];
        let html = render_share_page(&record(), &[t]);
        // Image inline, through the same-origin public media route, labelled
        // like the other attachments.
        assert!(html.contains(
            "<figcaption>照片 &lt;1&gt;.png · 2.0 KB</figcaption><a class=\"att-image\" href=\"/share/ab23cd/media/1780-photo.png\""
        ));
        assert!(html.contains(
            "<img loading=\"lazy\" src=\"/share/ab23cd/media/1780-photo.png\" alt=\"照片 &lt;1&gt;.png\">"
        ));
        // Video + audio are native players with controls.
        assert!(html.contains(
            "<video controls playsinline preload=\"metadata\" src=\"/share/ab23cd/media/1781-clip.mp4\"></video>"
        ));
        assert!(html.contains(
            "<audio controls preload=\"metadata\" src=\"/share/ab23cd/media/1782-voice.mp3\"></audio>"
        ));
        // Anything else stays a download link, never an inline embed.
        assert!(html.contains(
            "class=\"att-file\" href=\"/share/ab23cd/media/1783-notes.pdf\" download=\"notes.pdf\""
        ));
        assert!(html.contains("3.0 MB"));
        assert!(html.contains("512 B"));
        // No filesystem paths leak into media URLs.
        assert!(!html.contains("/tmp/project"));
    }

    #[test]
    fn attachment_only_turn_still_renders_and_ids_are_url_encoded() {
        let mut t = turn("", "");
        t.attachments = vec![AttachmentRef {
            id: "clip a&b.mp4".into(),
            name: "clip a&b.mp4".into(),
            kind: AttachmentRefKind::File,
            size: 10,
        }];
        let html = render_share_page(&record(), &[t]);
        assert!(html.contains("1 条消息"));
        assert!(html.contains("src=\"/share/ab23cd/media/clip%20a%26b.mp4\""));
        assert!(!html.contains("clip a&b.mp4\"></video>"));
    }

    #[test]
    fn empty_transcript_renders_a_readable_empty_state() {
        let html = render_share_page(&record(), &[]);
        assert!(html.contains("还没有可分享的对话内容"));
        assert!(html.contains("0 条消息"));
    }

    #[test]
    fn registry_round_trips_through_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state").join("shares.json");
        let mut registry = ShareRegistry::default();
        registry.shares.insert("ab23cd".into(), record());
        save_registry(&path, &registry).unwrap();
        let loaded = load_registry(&path);
        assert_eq!(loaded.shares.get("ab23cd"), Some(&record()));
        assert_eq!(
            loaded.share_of_sid("s1").map(|r| r.id.as_str()),
            Some("ab23cd")
        );
        assert!(loaded.share_of_sid("nope").is_none());
        // Corrupt file degrades to empty rather than panicking.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_registry(&path).shares.is_empty());
        // Missing file is empty too.
        assert!(load_registry(&tmp.path().join("absent.json"))
            .shares
            .is_empty());
    }
}
