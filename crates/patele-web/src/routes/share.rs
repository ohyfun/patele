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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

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
use serde_json::{json, Value};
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

    /// One share per chat is an invariant. Older data (or a lost-update race
    /// from another process on the same `state_dir`) can hold two ids pointing
    /// at the same `sid`; collapse each such group to its NEWEST record
    /// (`created_at`, then id as a deterministic tie-break). Returns whether
    /// anything changed so the caller can persist the cleanup.
    fn normalize_one_share_per_sid(&mut self) -> bool {
        let mut keep_by_sid: BTreeMap<String, String> = BTreeMap::new();
        for (id, record) in &self.shares {
            let replace = match keep_by_sid.get(&record.sid) {
                None => true,
                Some(current_id) => {
                    let current = self.shares.get(current_id);
                    match current {
                        None => true,
                        Some(current) => {
                            (&record.created_at, id) > (&current.created_at, current_id)
                        }
                    }
                }
            };
            if replace {
                keep_by_sid.insert(record.sid.clone(), id.clone());
            }
        }
        let keep_ids: HashSet<String> = keep_by_sid.values().cloned().collect();
        let before = self.shares.len();
        self.shares.retain(|id, _| keep_ids.contains(id));
        self.shares.len() != before
    }

    /// Store a chat's ONE share: any other id that pointed at the same session
    /// is dropped first, so no code path can create a second link for a chat.
    fn put_share(&mut self, record: ShareRecord) {
        let sid = record.sid.clone();
        self.shares.retain(|_, existing| existing.sid != sid);
        self.shares.insert(record.id.clone(), record);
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
    let mut registry = serde_json::from_slice(&raw).unwrap_or_else(|err| {
        tracing::warn!(path = %path.display(), %err, "shares.json unreadable; treating as empty");
        ShareRegistry::default()
    });
    if registry.normalize_one_share_per_sid() {
        tracing::warn!(
            path = %path.display(),
            "shares.json held multiple shares for one chat; collapsing to the newest per chat"
        );
        if let Err(err) = save_registry(path, &registry) {
            tracing::warn!(path = %path.display(), %err, "rewriting normalized shares.json failed");
        }
    }
    registry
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
    normalize_custom_share_id_lang(raw, false)
}

fn normalize_custom_share_id_lang(raw: &str, want_en: bool) -> Result<String, String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() < CUSTOM_SHARE_ID_MIN || id.len() > CUSTOM_SHARE_ID_MAX {
        return Err(if want_en {
            format!("Share ID must be {CUSTOM_SHARE_ID_MIN}–{CUSTOM_SHARE_ID_MAX} characters long")
        } else {
            format!("分享 ID 长度需为 {CUSTOM_SHARE_ID_MIN}–{CUSTOM_SHARE_ID_MAX} 个字符")
        });
    }
    if let Some(bad) = id.chars().find(|ch| !is_share_id_char(*ch)) {
        return Err(if want_en {
            format!(
                "Share ID cannot contain `{bad}`: lowercase letters and digits only, excluding 0, 1, 4, i, l, o"
            )
        } else {
            format!("分享 ID 不能包含 `{bad}`：只允许小写字母与数字，且不含 0、1、4、i、l、o")
        });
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
async fn resolve_for_share(
    app: &AppState,
    sid: &str,
    want_en: bool,
) -> Result<ResolvedSession, ResolveFailure> {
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
        .unwrap_or_else(|| {
            if want_en {
                "Untitled chat"
            } else {
                "未命名会话"
            }
            .to_string()
        });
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
    headers: HeaderMap,
    AxPath(sid): AxPath<String>,
) -> Response {
    let want_en = crate::routes::request_wants_english(&headers);
    if let Some(deny) = super::sessions_api::gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    if let Err(failure) = resolve_for_share(&app, &sid, want_en).await {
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
    headers: HeaderMap,
    AxPath(sid): AxPath<String>,
    body: Option<Json<ShareRequest>>,
) -> Response {
    let want_en = crate::routes::request_wants_english(&headers);
    if let Some(deny) = super::sessions_api::gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let resolved = match resolve_for_share(&app, &sid, want_en).await {
        Ok(resolved) => resolved,
        Err(failure) => return failure.into_response(&sid),
    };
    let requested = body.and_then(|Json(req)| req.share_id);
    let custom = match requested {
        Some(raw) => match normalize_custom_share_id_lang(&raw, want_en) {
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
                        Json(json!({"error": if want_en {
                            format!("Share ID `{id}` is already used by another chat")
                        } else {
                            format!("分享 ID `{id}` 已被其他会话使用")
                        }})),
                    )
                        .into_response();
                }
            }
            let created_at = registry
                .shares
                .get(&id)
                .map(|record| record.created_at.clone())
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            // One share per chat: re-keying drops every previous id of this sid.
            let record = ShareRecord {
                id,
                sid: sid.clone(),
                project_dir,
                title: resolved.title.clone(),
                created_at,
                created_by: Some(identity.id.clone()),
            };
            registry.put_share(record);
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
                    id,
                    sid: sid.clone(),
                    project_dir,
                    title: resolved.title.clone(),
                    created_at: Utc::now().to_rfc3339(),
                    created_by: Some(identity.id.clone()),
                };
                registry.put_share(record);
            }
        }
    }

    if let Err(err) = save_registry(&path, &registry) {
        tracing::warn!(%sid, %err, "saving shares.json failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": if want_en {
                format!("Failed to save share record: {err}")
            } else {
                format!("保存分享记录失败: {err}")
            }})),
        )
            .into_response();
    }
    let record = registry.share_of_sid(&sid);
    Json(share_payload(&sid, record)).into_response()
}

/// `GET /api/v1/shares` — every share the caller can manage, for the
/// Settings → 分享 panel.
///
/// Filtered by the same project visibility every other listing uses: a share
/// is listed when its session resolves and the caller can see that session's
/// project. A share whose session no longer resolves (orphan) is shown only to
/// the admin/operator so it can be cleaned up.
#[utoipa::path(
    get,
    path = "/api/v1/shares",
    tag = "sessions",
    responses(
        (status = 200, description = "Shares `{shares: [{id, sid, project, title, path, created_at, created_by}]}`", body = serde_json::Value),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_list_shares(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> Response {
    let Some(gw) = app.gateway.as_ref() else {
        return super::sessions_api::no_gateway();
    };
    let mut registry = load_registry(&registry_path(&app.paths));
    registry.normalize_one_share_per_sid();
    let records: Vec<ShareRecord> = registry.shares.into_values().collect();
    let resolved = {
        let guard = patele_im::latency::gateway_lock(gw, "web.share.list").await;
        records
            .into_iter()
            .map(|record| {
                let resolved = guard.session_resolve_any(&record.sid);
                (record, resolved)
            })
            .collect::<Vec<_>>()
    };
    let mut shares: Vec<serde_json::Value> = Vec::new();
    for (record, resolved) in resolved {
        let project = match resolved {
            Some(resolved) => {
                if !super::api_v1::can_see_project(&app, &identity, &resolved.project) {
                    continue;
                }
                Some(resolved.project)
            }
            None => {
                // Orphan (its session is gone): operator-only cleanup surface.
                if !identity.is_admin {
                    continue;
                }
                None
            }
        };
        shares.push(json!({
            "id": record.id,
            "sid": record.sid,
            "project": project,
            "title": record.title,
            "path": format!("/share/{}", record.id),
            "created_at": record.created_at,
            "created_by": record.created_by,
        }));
    }
    shares.sort_by(|a, b| {
        let a = a.get("created_at").and_then(Value::as_str).unwrap_or("");
        let b = b.get("created_at").and_then(Value::as_str).unwrap_or("");
        b.cmp(a)
    });
    Json(json!({"shares": shares})).into_response()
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
    if let Err(failure) = resolve_for_share(&app, &sid, false).await {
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

fn not_found_page(want_en: bool) -> Response {
    let (lang, title, heading, body) = if want_en {
        (
            "en",
            "Share not found · patele",
            "Share not found or revoked",
            "This share link is no longer valid.",
        )
    } else {
        (
            "zh-CN",
            "分享不存在 · patele",
            "分享不存在或已取消",
            "这个分享链接已失效。",
        )
    };
    let html = format!(
        "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"robots\" content=\"noindex, nofollow\"><title>{title}</title>\
<style>{BASE_CSS}.empty{{margin:18vh auto;text-align:center}}.empty h1{{font-size:20px;margin:0 0 8px}}.empty p{{color:var(--muted);margin:0;font-size:14px}}</style>\
</head><body><main class=\"page\"><div class=\"empty\"><h1>{heading}</h1>\
<p>{body}</p></div></main></body></html>"
    );
    html_response(StatusCode::NOT_FOUND, html)
}

/// `GET /share/{id}` (no auth) — render the shared conversation as a static,
/// script-free HTML page. 404 page for unknown/revoked ids or a session whose
/// chat directory no longer exists.
async fn handle_public_share(
    State(app): State<AppState>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    let want_en = crate::routes::request_wants_english(&headers);
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > CUSTOM_SHARE_ID_MAX || !id.chars().all(is_share_id_char) {
        return not_found_page(want_en);
    }
    let registry = load_registry(&registry_path(&app.paths));
    let Some(record) = registry.shares.get(&id).cloned() else {
        return not_found_page(want_en);
    };
    let project_dir = PathBuf::from(&record.project_dir);
    if !chat_dir(&project_dir, &record.sid).is_dir() {
        return not_found_page(want_en);
    }
    if let Ok(meta) = read_session_meta(&project_dir, &record.sid) {
        let mut meta = meta;
        patele_im::gateway::ensure_adopted_turns(&project_dir, &record.sid, &mut meta);
    }
    let stamp = turns_file_stamp(&project_dir, &record.sid);
    let signature = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        record.title, record.created_at, stamp.0, stamp.1, want_en
    );
    if let Some(html) = cached_share_page(&id, &signature) {
        return html_response(StatusCode::OK, html);
    }
    let turns = read_all_turns(&project_dir, &record.sid).unwrap_or_default();
    let html = render_share_page_lang(&record, &turns, want_en);
    store_share_page(&id, signature, html.clone());
    html_response(StatusCode::OK, html)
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
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return missing();
    }
    let stamp = turns_file_stamp(&project_dir, &record.sid);
    let signature = format!("{}\u{1f}{}", stamp.0, stamp.1);
    let media_ids = match cached_share_media_ids(&id, &signature) {
        Some(ids) => ids,
        None => {
            let turns = read_all_turns(&project_dir, &record.sid).unwrap_or_default();
            let ids = collect_share_media_ids(&turns);
            store_share_media_ids(&id, signature, ids.clone());
            ids
        }
    };
    if !media_ids.contains(&name) {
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

const BASE_CSS: &str = r#"
@font-face{font-family:'Outfit';src:url('/fonts/Outfit-Variable.woff2') format('woff2');font-weight:100 900;font-style:normal;font-display:swap}
@font-face{font-family:'IBM Plex Mono';src:url('/fonts/IBMPlexMono-Regular.woff2') format('woff2');font-weight:400;font-style:normal;font-display:swap}
@font-face{font-family:'IBM Plex Mono';src:url('/fonts/IBMPlexMono-Medium.woff2') format('woff2');font-weight:500;font-style:normal;font-display:swap}
:root{color-scheme:light dark;--bg:#FFFFFF;--soft:#F4F4F5;--bubble:#ECECEE;--pre:#FAFAFB;--text:#1F2328;--muted:#6B7280;--faint:#9CA3AF;--border:#E6E6E9;--border-soft:#EFEFF1;--link:#0E7490;--sans:'Outfit',-apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Hiragino Sans GB","Microsoft YaHei",sans-serif;--mono:'IBM Plex Mono',Menlo,Consolas,monospace}
@media (prefers-color-scheme:dark){:root{--bg:#0F1013;--soft:#1E2025;--bubble:#272930;--pre:#141519;--text:#ECEDEE;--muted:#A3A8B3;--faint:#6B7280;--border:#2C2E34;--border-soft:#222429;--link:#67e8f9}}
*{box-sizing:border-box}
html,body{margin:0;padding:0;background:var(--bg);color:var(--text)}
body{font:16px/1.62 var(--sans);-webkit-font-smoothing:antialiased;-moz-osx-font-smoothing:grayscale;font-variant-numeric:tabular-nums}
.page{max-width:48rem;margin:0 auto;padding:36px 20px 72px}
.head{margin-bottom:20px;padding-bottom:14px;border-bottom:1px solid var(--border)}
.head h1{margin:0 0 6px;font-size:24px;line-height:1.35;font-weight:650;word-break:break-word;text-wrap:balance}
.head .meta{margin:0;color:var(--muted);font-size:13px}
.chat{display:flex;flex-direction:column;gap:8px}
.msg{display:flex;flex-direction:column;gap:3px;max-width:100%}
.msg.user{align-self:flex-end;align-items:flex-end;max-width:min(82%,34rem);background:var(--bubble);border:none;border-radius:18px 18px 4px 18px;padding:9px 14px}
.msg.assistant{align-self:flex-start;max-width:100%}
.msg .body{white-space:normal;word-break:break-word;overflow-wrap:anywhere;line-height:1.62}
.msg.user .body{font-size:15px;line-height:1.6}
.msg.assistant .body{font-size:16px}
.msg :where(p,ul,ol,pre,blockquote,table){margin:0 0 .5rem}
.msg :where(p,ul,ol,pre,blockquote,table):last-child{margin-bottom:0}
.msg h1,.msg h2,.msg h3,.msg h4,.msg h5,.msg h6{line-height:1.35;margin:.8rem 0 .4rem;font-weight:650}
.msg h1{font-size:1.3em}.msg h2{font-size:1.17em}.msg h3{font-size:1.05em}
.msg :where(h1,h2,h3,h4,h5,h6):first-child{margin-top:0}
.msg ul,.msg ol{margin:.42rem 0;padding-left:1.4rem}
.msg li{margin:.18em 0}
.msg a{color:var(--link);text-decoration:underline;text-underline-offset:2px}
.msg :where(p,li)>code{font:0.88em/1.6 var(--mono);background:var(--soft);padding:.12em .35em;border-radius:4px}
.msg pre{overflow-x:auto;padding:10px 12px;border:1px solid var(--border);border-radius:10px;background:var(--pre)}
.msg pre code{font:0.85em/1.58 var(--mono);background:none;padding:0;white-space:pre}
.msg blockquote{border-left:3px solid var(--border);padding:0 .9em;margin-left:0;color:var(--muted)}
.msg hr{border:none;border-top:1px solid var(--border);margin:1em 0}
.msg table{display:block;max-width:100%;overflow-x:auto;border-collapse:collapse;font-size:0.94em}
.msg th,.msg td{padding:6px 10px;border:1px solid var(--border)}
.msg th{background:var(--soft);text-align:left}
.msg img{max-width:100%;height:auto;border-radius:8px}
.msg input[type=checkbox]{margin-right:.4em}
.msg figure.att.inline{margin:8px 0}
.foot{margin-top:32px;padding-top:14px;border-top:1px solid var(--border);color:var(--muted);font-size:12px;text-wrap:pretty}
.card{background:var(--soft);border:1px solid var(--border);border-radius:12px;padding:24px;text-align:center}
.atts{display:flex;flex-direction:column;gap:12px;margin-top:8px;width:100%}
.msg.user .atts{align-items:flex-end}
.att{margin:0;display:flex;flex-direction:column;gap:6px}
.msg.user .att{align-items:flex-end}
.att figcaption{font-size:12px;color:var(--muted);word-break:break-all;text-align:left}
.att video{display:block;width:100%;max-height:520px;border-radius:10px;background:#000}
.att audio{width:100%}
.att-image{display:inline-block;max-width:100%}
.att-image img{display:block;max-width:100%;max-height:520px;border:1px solid var(--border);border-radius:10px;background:var(--soft);object-fit:contain}
.att-file{display:inline-flex;align-items:center;gap:8px;padding:10px 12px;border:1px solid var(--border);border-radius:10px;background:var(--soft);color:var(--text);text-decoration:none;font-size:14px;word-break:break-all}
.att-file span{color:var(--muted);font-size:12px;white-space:nowrap}
.msg .body .att.inline{margin:10px 0}
.msg .body .att.inline:first-child{margin-top:0}
.msg .body .att-image img{max-width:100%;max-height:520px;border:1px solid var(--border);border-radius:10px;background:var(--soft);object-fit:contain}
.empty{margin:18vh auto;text-align:center}
.empty h1{font-size:20px;margin:0 0 8px;text-wrap:balance}
.empty p{color:var(--muted);margin:0;font-size:14px}
@media (max-width:820px){
  .page{padding:16px 11px 48px}
  .head{margin-bottom:14px;padding-bottom:12px}
  .head h1{font-size:20px}
  .chat{gap:6px}
  .msg{max-width:100%;gap:2px}
  .msg.user{max-width:92%;padding:8px 12px;border-radius:16px 16px 4px 16px}
  .msg.user .body{font-size:14.6px}
  .msg.assistant .body{font-size:15.2px;line-height:1.6}
  .msg :where(p,ul,ol,pre,blockquote,table){margin:0 0 .42rem}
  .foot{margin-top:24px}
}
"#;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineMediaKind {
    Image,
    Video,
    Audio,
}

fn inline_media_kind(content_type: &str) -> Option<InlineMediaKind> {
    if content_type.starts_with("image/") {
        Some(InlineMediaKind::Image)
    } else if content_type.starts_with("video/") {
        Some(InlineMediaKind::Video)
    } else if content_type.starts_with("audio/") {
        Some(InlineMediaKind::Audio)
    } else {
        None
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract the staged upload basename from an absolute path, a project-upload
/// API URL, or a relative `.patele/uploads/...` reference. Only that fixed
/// project upload directory is shareable via the public media route.
fn upload_id_from_reference(raw: &str) -> Option<String> {
    let mut value = raw.trim();
    if let Some(stripped) = value.strip_prefix('<').and_then(|v| v.split_once('>')) {
        value = stripped.0;
    }
    let without_fragment = value.split(['?', '#']).next().unwrap_or(value);
    let decoded = percent_decode(without_fragment).replace('\\', "/");
    let tail = if let Some(idx) = decoded.rfind("/.patele/uploads/") {
        &decoded[idx + "/.patele/uploads/".len()..]
    } else if let Some(rest) = decoded.strip_prefix(".patele/uploads/") {
        rest
    } else {
        // Accept `/api/v1/projects/<slug>/uploads/<id>` and same-host absolute
        // forms of it; arbitrary paths containing `/uploads/` are rejected
        // unless the prefix is a project-upload URL.
        let idx = decoded.rfind("/uploads/")?;
        let before = &decoded[..idx];
        if before.contains("/api/v1/projects/") || before.starts_with("api/v1/projects/") {
            &decoded[idx + "/uploads/".len()..]
        } else {
            return None;
        }
    };
    let id = tail.split('/').next()?;
    if id.is_empty() || id == "." || id == ".." || id.contains('/') {
        return None;
    }
    Some(id.to_string())
}

/// `1780000000000-chart.png` → `chart.png` (same display convention as chat
/// attachment refs).
fn upload_display_name(id: &str) -> String {
    let bytes = id.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && bytes.get(i) == Some(&b'-') {
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 && bytes.get(j) == Some(&b'-') && j + 1 < bytes.len() {
            return id[j + 1..].to_string();
        }
        if i + 1 < bytes.len() {
            return id[i + 1..].to_string();
        }
    }
    id.to_string()
}

fn attachment_kind_from_key(key: &str) -> AttachmentRefKind {
    if key == "image_path" {
        AttachmentRefKind::Image
    } else {
        AttachmentRefKind::File
    }
}

/// Remove `[attachment image_path|file_path="…"]` lines from a message and
/// return them as share attachment refs. Only project-upload paths qualify;
/// anything else stays visible text (never an arbitrary filesystem path).
fn extract_attachment_lines(text: &str) -> (String, Vec<AttachmentRef>) {
    let mut kept = Vec::new();
    let mut attachments = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let parsed = trimmed
            .strip_prefix("[attachment ")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inner| inner.split_once("=\""))
            .and_then(|(key, rest)| rest.strip_suffix('"').map(|path| (key.trim(), path)))
            .and_then(|(key, path)| {
                if key != "image_path" && key != "file_path" {
                    return None;
                }
                upload_id_from_reference(path).map(|id| (key, id))
            });
        if let Some((key, id)) = parsed {
            if seen.insert(id.clone()) {
                attachments.push(AttachmentRef {
                    id: id.clone(),
                    name: upload_display_name(&id),
                    kind: attachment_kind_from_key(key),
                    size: 0,
                });
            }
            continue;
        }
        kept.push(line);
    }
    (kept.join("\n").trim_end().to_string(), attachments)
}

fn media_markup_for_upload(
    share_id: &str,
    id: &str,
    label: &str,
) -> Option<(InlineMediaKind, String)> {
    let content_type = crate::routes::media::inline_media_content_type(Path::new(id))?;
    let kind = inline_media_kind(content_type)?;
    let url = format!("/share/{}/media/{}", share_id, percent_encode_segment(id));
    let alt = if label.trim().is_empty() {
        upload_display_name(id)
    } else {
        label.trim().to_string()
    };
    let caption = escape_html(&alt);
    let html = match kind {
        InlineMediaKind::Image => format!(
            "<figure class=\"att inline\"><a class=\"att-image\" href=\"{url}\" target=\"_blank\" rel=\"noopener\">\
             <img loading=\"lazy\" src=\"{url}\" alt=\"{caption}\"></a></figure>"
        ),
        InlineMediaKind::Video => format!(
            "<figure class=\"att inline\"><video controls playsinline preload=\"metadata\" src=\"{url}\"></video>\
             <figcaption>{caption}</figcaption></figure>"
        ),
        InlineMediaKind::Audio => format!(
            "<figure class=\"att inline\"><audio controls preload=\"metadata\" src=\"{url}\"></audio>\
             <figcaption>{caption}</figcaption></figure>"
        ),
    };
    Some((kind, html))
}

fn try_parse_markdown_media(text: &str, start: usize) -> Option<(usize, String, String, String)> {
    let rest = &text[start..];
    let (open_len, _is_image) = if rest.starts_with("![") {
        (2, true)
    } else if rest.starts_with('[') {
        (1, false)
    } else {
        return None;
    };
    let close_rel = rest[open_len..].find(']')?;
    let close = start + open_len + close_rel;
    if text.as_bytes().get(close + 1) != Some(&b'(') {
        return None;
    }
    let end_rel = text[close + 2..].find(')')?;
    let end = close + 2 + end_rel;
    let label = text[start + open_len..close].to_string();
    let raw_url = text[close + 2..end].trim();
    let url = if let Some(inner) = raw_url.strip_prefix('<') {
        inner.split_once('>').map(|(u, _)| u).unwrap_or(raw_url)
    } else {
        raw_url.split_whitespace().next().unwrap_or("")
    };
    let id = upload_id_from_reference(url)?;
    let content_type = crate::routes::media::inline_media_content_type(Path::new(&id))?;
    inline_media_kind(content_type)?;
    Some((end + 1 - start, id, label, url.to_string()))
}

fn try_parse_raw_media_tag(text: &str, start: usize) -> Option<(usize, String, String, String)> {
    let rest = &text[start..];
    if !rest.starts_with('<') {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    let (tag, close_tag) = if lower.starts_with("<video")
        && lower
            .as_bytes()
            .get(6)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    {
        ("video", "</video>")
    } else if lower.starts_with("<audio")
        && lower
            .as_bytes()
            .get(6)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    {
        ("audio", "</audio>")
    } else if lower.starts_with("<img")
        && lower
            .as_bytes()
            .get(4)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    {
        ("img", "")
    } else {
        return None;
    };
    let open_end = rest.find('>')?;
    let open_tag = &rest[..=open_end];
    let src_idx = open_tag.find("src=")?;
    let after_src = &open_tag[src_idx + 4..];
    let (quote, raw_src) = if let Some(rest) = after_src.strip_prefix('"') {
        ('"', rest.split_once('"').map(|(v, _)| v)?)
    } else if let Some(rest) = after_src.strip_prefix('\'') {
        ('\'', rest.split_once('\'').map(|(v, _)| v)?)
    } else {
        (' ', after_src.split_whitespace().next().unwrap_or(""))
    };
    let _ = quote;
    let id = upload_id_from_reference(raw_src)?;
    let content_type = crate::routes::media::inline_media_content_type(Path::new(&id))?;
    inline_media_kind(content_type)?;
    let consumed = if !close_tag.is_empty() {
        lower[open_end + 1..]
            .find(close_tag)
            .map(|idx| open_end + 1 + idx + close_tag.len())
            .unwrap_or(open_end + 1)
    } else {
        open_end + 1
    };
    let alt = if tag == "img" {
        // Keep a simple alt="..." attribute when present.
        open_tag
            .find("alt=")
            .and_then(|idx| {
                let rest = open_tag[idx + 4..].trim_start_matches([' ', '\t']);
                rest.strip_prefix('"')
                    .and_then(|r| r.split_once('"').map(|(v, _)| v.to_string()))
                    .or_else(|| {
                        rest.strip_prefix('\'')
                            .and_then(|r| r.split_once('\'').map(|(v, _)| v.to_string()))
                    })
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    Some((consumed, id, alt, raw_src.to_string()))
}

/// Same URL-scheme gate the file-preview Markdown renderer uses: relative
/// links and http/https/mailto/tel survive; `javascript:`/`data:` become `#`.
fn share_markdown_url_is_safe(url: &str) -> bool {
    let normalized: String = url
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    if normalized.contains('\\') {
        return false;
    }
    let first_segment = normalized.split(['/', '#', '?']).next().unwrap_or_default();
    match first_segment.split_once(':') {
        Some((scheme, _)) => matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto" | "tel"
        ),
        None => true,
    }
}

/// Render one message body for the public share page as Markdown (same GFM
/// flavor as the chat: bold/italic, code blocks, lists, task lists, tables,
/// blockquotes, headings, links; single newlines become `<br>` like the chat's
/// `breaks: true`). Upload media references — Markdown image/link syntax and
/// simple `<img>/<video>/<audio>` tags pointing at project uploads — become
/// native players instead of being inlined as links. Raw HTML stays visible as
/// escaped text (never executed). Returns the rendered HTML and every media id
/// the text referenced (the media route allows exactly that set).
fn render_share_text(share_id: &str, text: &str) -> (String, Vec<String>) {
    use pulldown_cmark::{html, Event, Options, Parser, Tag};

    let (clean, _) = extract_attachment_lines(text);
    let mut marked = String::with_capacity(clean.len() + 32);
    let mut placeholders: Vec<(String, String)> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut plain_start = 0usize;
    let mut i = 0usize;
    while i < clean.len() {
        let parsed = if clean[i..].starts_with("![") || clean[i..].starts_with('[') {
            try_parse_markdown_media(&clean, i)
        } else if clean[i..].starts_with('<') {
            try_parse_raw_media_tag(&clean, i).or_else(|| try_parse_markdown_media(&clean, i))
        } else {
            None
        };
        if let Some((consumed, id, label, _)) = parsed {
            if let Some((_kind, markup)) = media_markup_for_upload(share_id, &id, &label) {
                marked.push_str(&clean[plain_start..i]);
                let token = format!("PATELEMEDIATOKEN{}END", placeholders.len());
                marked.push_str("\n\n");
                marked.push_str(&token);
                marked.push_str("\n\n");
                placeholders.push((token, markup));
                if !ids.contains(&id) {
                    ids.push(id);
                }
                i += consumed;
                plain_start = i;
                continue;
            }
        }
        i += clean[i..].chars().next().map_or(1, char::len_utf8);
    }
    marked.push_str(&clean[plain_start..]);

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let events: Vec<_> = Parser::new_ext(&marked, options)
        .map(|event| match event {
            // Raw HTML never executes on the public page: show it as text.
            Event::Html(html) | Event::InlineHtml(html) => Event::Text(html),
            // Chat parity: a single newline is a line break (marked breaks: true).
            Event::SoftBreak => Event::HardBreak,
            Event::Start(mut tag) => {
                if let Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } = &mut tag {
                    if !share_markdown_url_is_safe(dest_url) {
                        *dest_url = "#".into();
                    }
                }
                Event::Start(tag)
            }
            other => other,
        })
        .collect();
    let mut out = String::with_capacity(marked.len() + 64);
    html::push_html(&mut out, events.into_iter());
    for (token, markup) in placeholders {
        let wrapped = format!("<p>{token}</p>");
        if out.contains(&wrapped) {
            out = out.replace(&wrapped, &markup);
        } else {
            out = out.replace(&token, &markup);
        }
    }
    (out, ids)
}

/// Media upload ids referenced by Markdown image/link syntax or simple
/// `<img>/<video>/<audio>` tags in one message body. Mirrors the scanner in
/// [`render_share_text`] WITHOUT running pulldown-cmark or building HTML.
fn extract_media_ids_from_text(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut i = 0usize;
    while i < text.len() {
        let parsed = if text[i..].starts_with("![") || text[i..].starts_with('[') {
            try_parse_markdown_media(text, i)
        } else if text[i..].starts_with('<') {
            try_parse_raw_media_tag(text, i).or_else(|| try_parse_markdown_media(text, i))
        } else {
            None
        };
        if let Some((consumed, id, _label, _raw)) = parsed {
            if !ids.contains(&id) {
                ids.push(id);
            }
            i += consumed;
            continue;
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    ids
}

/// Every project-upload id referenced by a shared transcript (turn attachments,
/// attachment marker lines, or Markdown/HTML media links in either message).
fn collect_share_media_ids(turns: &[TurnRecord]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for turn in turns {
        for attachment in &turn.attachments {
            ids.insert(attachment.id.clone());
        }
        for text in [&turn.user, &turn.assistant] {
            let (clean, attachments) = extract_attachment_lines(text);
            for attachment in attachments {
                ids.insert(attachment.id);
            }
            ids.extend(extract_media_ids_from_text(&clean));
        }
    }
    ids
}

/// Bounded cache for the public share page HTML and each session's media-id
/// set. Callers check the registry first (revocation is immediate) and key
/// entries on the `turns.jsonl` `(len, mtime_ns)` stamp, so edited turns
/// invalidate automatically.
#[derive(Default)]
struct ShareRenderCache {
    pages: HashMap<String, (String, String)>,
    media: HashMap<String, (String, HashSet<String>)>,
}

fn share_render_cache() -> &'static Mutex<ShareRenderCache> {
    static CACHE: OnceLock<Mutex<ShareRenderCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ShareRenderCache::default()))
}

fn turns_file_stamp(project_dir: &Path, sid: &str) -> (u64, u128) {
    let path = chat_dir(project_dir, sid).join("turns.jsonl");
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (meta.len(), mtime_ns)
}

fn cached_share_page(share_id: &str, signature: &str) -> Option<String> {
    let cache = share_render_cache().lock().ok()?;
    cache
        .pages
        .get(share_id)
        .filter(|(sig, _)| sig == signature)
        .map(|(_, html)| html.clone())
}

fn store_share_page(share_id: &str, signature: String, html: String) {
    if let Ok(mut cache) = share_render_cache().lock() {
        if cache.pages.len() >= 64 && !cache.pages.contains_key(share_id) {
            cache.pages.clear();
        }
        cache.pages.insert(share_id.to_string(), (signature, html));
    }
}

fn cached_share_media_ids(share_id: &str, signature: &str) -> Option<HashSet<String>> {
    let cache = share_render_cache().lock().ok()?;
    cache
        .media
        .get(share_id)
        .filter(|(sig, _)| sig == signature)
        .map(|(_, ids)| ids.clone())
}

fn store_share_media_ids(share_id: &str, signature: String, ids: HashSet<String>) {
    if let Ok(mut cache) = share_render_cache().lock() {
        if cache.media.len() >= 64 && !cache.media.contains_key(share_id) {
            cache.media.clear();
        }
        cache.media.insert(share_id.to_string(), (signature, ids));
    }
}

fn share_upload_size(project_dir: &Path, id: &str) -> u64 {
    std::fs::metadata(patele_im::transport::project_uploads_dir(project_dir).join(id))
        .map(|meta| meta.len())
        .unwrap_or(0)
}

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
        let size_bare = human_size(attachment.size);
        let size = if attachment.size > 0 {
            format!(" · {size_bare}")
        } else {
            String::new()
        };
        let is_image_ref = attachment.kind == AttachmentRefKind::Image;
        let content_type = crate::routes::media::inline_media_content_type(Path::new(
            &attachment.id,
        ))
        .or_else(|| crate::routes::media::inline_media_content_type(Path::new(&attachment.name)));
        match content_type {
            Some(ct) if ct.starts_with("image/") || is_image_ref => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name}{size}</figcaption>\
                     <a class=\"att-image\" href=\"{url}\" target=\"_blank\" rel=\"noopener\">\
                     <img loading=\"lazy\" src=\"{url}\" alt=\"{name}\"></a></figure>"
                ));
            }
            Some(ct) if ct.starts_with("audio/") => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name}{size}</figcaption>\
                     <audio controls preload=\"metadata\" src=\"{url}\"></audio></figure>"
                ));
            }
            Some(ct) if ct.starts_with("video/") => {
                out.push_str(&format!(
                    "<figure class=\"att\"><figcaption>{name}{size}</figcaption>\
                     <video controls playsinline preload=\"metadata\" src=\"{url}\"></video></figure>"
                ));
            }
            _ => {
                out.push_str(&format!(
                    "<a class=\"att-file\" href=\"{url}\" download=\"{name}\">📎 {name} <span>{size_bare}</span></a>"
                ));
            }
        }
    }
    out.push_str("</div>");
    out
}

struct RenderedShareMessage {
    html: String,
    attachments: Vec<AttachmentRef>,
}

fn render_share_message(record: &ShareRecord, text: &str) -> RenderedShareMessage {
    let (clean, mut attachments) = extract_attachment_lines(text);
    for attachment in &mut attachments {
        attachment.size = share_upload_size(Path::new(&record.project_dir), &attachment.id);
    }
    let (html, _media_ids) = render_share_text(&record.id, &clean);
    RenderedShareMessage { html, attachments }
}

fn merge_share_attachments(
    base: Vec<AttachmentRef>,
    extra: Vec<AttachmentRef>,
) -> Vec<AttachmentRef> {
    let mut seen = HashSet::new();
    base.into_iter()
        .chain(extra)
        .filter(|attachment| seen.insert(attachment.id.clone()))
        .collect()
}

/// Render the shared page for one chat. Pure (registry record + turns in,
/// HTML out) so it is unit-testable: only user/assistant text and attachment
/// media/links are emitted — tool calls, thinking/step records, status, usage
/// and errors are dropped.
pub fn render_share_page(record: &ShareRecord, turns: &[TurnRecord]) -> String {
    render_share_page_lang(record, turns, false)
}

pub fn render_share_page_lang(record: &ShareRecord, turns: &[TurnRecord], want_en: bool) -> String {
    let mut messages = String::new();
    let mut count = 0usize;
    for turn in turns {
        let user = render_share_message(record, turn.user.trim());
        if !user.html.is_empty() || !user.attachments.is_empty() {
            messages.push_str("<article class=\"msg user\">");
            if !user.html.is_empty() {
                messages.push_str("<div class=\"body\">");
                messages.push_str(&user.html);
                messages.push_str("</div>");
            }
            messages.push_str(&render_share_attachments(&record.id, &user.attachments));
            messages.push_str("</article>\n");
            count += 1;
        }
        let assistant = render_share_message(record, turn.assistant.trim());
        let attachments = merge_share_attachments(turn.attachments.clone(), assistant.attachments);
        if !assistant.html.is_empty() || !attachments.is_empty() {
            messages.push_str("<article class=\"msg assistant\">");
            if !assistant.html.is_empty() {
                messages.push_str("<div class=\"body\">");
                messages.push_str(&assistant.html);
                messages.push_str("</div>");
            }
            messages.push_str(&render_share_attachments(&record.id, &attachments));
            messages.push_str("</article>\n");
            count += 1;
        }
    }
    let title = if record.title.trim().is_empty() {
        if want_en {
            "Shared chat"
        } else {
            "对话分享"
        }
    } else {
        record.title.trim()
    };
    let date = record.created_at.get(..10).unwrap_or(&record.created_at);
    let body = if count == 0 {
        if want_en {
            "<div class=\"card\">This chat has no shareable messages yet.</div>".to_string()
        } else {
            "<div class=\"card\">这个会话还没有可分享的对话内容。</div>".to_string()
        }
    } else {
        format!("<section class=\"chat\">\n{messages}</section>")
    };
    let (html_lang, page_suffix, meta, footer) = if want_en {
        (
            "en",
            "patele share",
            format!(
                "{count} message{} · shared on {date}",
                if count == 1 { "" } else { "s" }
            ),
            "Shared by patele · read-only page with chat messages and media only (no thinking or tool calls)",
        )
    } else {
        (
            "zh-CN",
            "patele 分享",
            format!("{count} 条消息 · 分享于 {date}"),
            "由 patele 分享 · 只读页面，仅包含对话正文与媒体文件（不含思考过程与工具调用）",
        )
    };
    format!(
        "<!doctype html>\n<html lang=\"{html_lang}\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<meta name=\"robots\" content=\"noindex, nofollow\">\n\
<title>{title} · {page_suffix}</title>\n<style>{BASE_CSS}</style>\n</head>\n<body>\n\
<main class=\"page\">\n<header class=\"head\">\n<h1>{title}</h1>\n\
<p class=\"meta\">{meta}</p>\n</header>\n{body}\n\
<footer class=\"foot\">{footer}</footer>\n\
</main>\n</body>\n</html>\n",
        title = escape_html(title),
        page_suffix = page_suffix,
        meta = escape_html(&meta),
        body = body,
        footer = footer,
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
        // The article text, rendered as Markdown with raw HTML escaped.
        assert!(html.contains("你好 &lt;world&gt;"));
        assert!(html.contains("<strong>回复</strong> &amp; 更多"));
        assert!(html.contains("只有回复"));
        // Speaker labels ("你" / "助手") are gone from the public page.
        assert!(!html.contains("class=\"who\""));
        assert!(!html.contains(">你<"));
        assert!(!html.contains(">助手<"));
        // Chat parity: user bubbles are right-aligned with the same shape.
        assert!(html.contains(".msg.user{align-self:flex-end"));
        assert!(html.contains("border-radius:18px 18px 4px 18px"));
        assert!(html.contains(".msg.assistant{align-self:flex-start"));
        assert!(html.contains("class=\"msg user\""));
        assert!(html.contains("class=\"msg assistant\""));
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
    fn rendered_page_inlines_user_attachments_markdown_and_raw_media() {
        let mut t = turn(
            "看看这个视频和图片\n\n[attachment file_path=\"/home/u/project/.patele/uploads/1780-clip.mp4\"]\n[attachment image_path=\"/home/u/project/.patele/uploads/1781-photo.png\"]",
            "视频：[演示](/api/v1/projects/demo/uploads/1780-clip.mp4)\n\n语音：[语音](/api/v1/projects/demo/uploads/1782-voice.mp3)\n\n![配图](/api/v1/projects/demo/uploads/1781-photo.png)\n\n<video src=\"/api/v1/projects/demo/uploads/1783-raw.webm\"></video>",
        );
        t.attachments = Vec::new();
        let turns = [t];
        let html = render_share_page(&record(), &turns);
        assert!(html.contains("看看这个视频和图片"));
        assert!(html.contains("<video controls playsinline preload=\"metadata\" src=\"/share/ab23cd/media/1780-clip.mp4\">"));
        assert!(html.contains(
            "<img loading=\"lazy\" src=\"/share/ab23cd/media/1781-photo.png\" alt=\"配图\">"
        ));
        assert!(html.contains(
            "<audio controls preload=\"metadata\" src=\"/share/ab23cd/media/1782-voice.mp3\">"
        ));
        assert!(html.contains("<video controls playsinline preload=\"metadata\" src=\"/share/ab23cd/media/1783-raw.webm\">"));
        assert!(html.contains("演示") && html.contains("语音"));
        assert!(!html.contains("[attachment "));
        assert!(!html.contains("/home/u/project"));
        assert!(!html.contains("/api/v1/projects/demo/uploads"));
        let ids = collect_share_media_ids(&turns);
        for id in [
            "1780-clip.mp4",
            "1781-photo.png",
            "1782-voice.mp3",
            "1783-raw.webm",
        ] {
            assert!(
                ids.contains(id),
                "missing referenced media id {id}: {ids:?}"
            );
        }
        assert!(!ids.contains("secret.png"));
    }

    #[test]
    fn unsafe_or_external_media_markup_stays_text() {
        let t = turn(
            "",
            "[external](https://evil.example/clip.mp4) [js](javascript:alert(1))\n\n<video src=\"javascript:alert(1)\"></video>",
        );
        let html = render_share_page(&record(), &[t]);
        assert!(!html.contains("<video "));
        assert!(!html.contains("href=\"javascript"));
        // Raw HTML is shown escaped, never as a live tag/attribute.
        assert!(html.contains("&lt;video"));
        assert!(html.contains("https://evil.example/clip.mp4"));
        assert!(collect_share_media_ids(&[turn("", "")]).is_empty());
    }

    #[test]
    fn empty_transcript_renders_a_readable_empty_state() {
        let html = render_share_page(&record(), &[]);
        assert!(html.contains("还没有可分享的对话内容"));
        assert!(html.contains("0 条消息"));
    }

    #[test]
    fn shared_page_renders_chat_flavoured_markdown() {
        let assistant = "# Title\n\n**bold** and `code`\n\n- one\n- two\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n```rust\nfn main() {}\n```\n\n<script>alert(1)</script>\n\n[bad](javascript:alert(1)) [ok](https://example.com/x)";
        let html = render_share_page(&record(), &[turn("q", assistant)]);
        assert!(html.contains("<h1>Title</h1>"), "{html}");
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("<li>one</li>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("<pre><code class=\"language-rust\">"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("href=\"javascript"));
        assert!(html.contains("href=\"https://example.com/x\""));
    }

    #[test]
    fn duplicate_shares_for_one_chat_collapse_to_the_newest() {
        let mut registry = ShareRegistry::default();
        let mut older = record();
        older.id = "older2".into();
        older.created_at = "2026-12-19T00:00:00Z".into();
        let mut newer = record();
        newer.id = "newer3".into();
        newer.created_at = "2026-12-21T00:00:00Z".into();
        registry.shares.insert(older.id.clone(), older);
        registry.shares.insert(newer.id.clone(), newer);
        assert_eq!(registry.shares.len(), 2);
        assert!(registry.normalize_one_share_per_sid());
        assert_eq!(registry.shares.len(), 1);
        assert_eq!(
            registry.share_of_sid("s1").map(|r| r.id.as_str()),
            Some("newer3")
        );
        // put_share enforces the invariant on every write.
        let mut extra = record();
        extra.id = "other4".into();
        registry.put_share(extra);
        assert_eq!(registry.shares.len(), 1);
        assert_eq!(
            registry.share_of_sid("s1").map(|r| r.id.as_str()),
            Some("other4")
        );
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
    #[test]
    fn english_share_page_uses_english_chrome() {
        let turns = vec![turn("hello", "world")];
        let html = render_share_page_lang(&record(), &turns, true);
        assert!(html.contains("<html lang=\"en\">"));
        assert!(html.contains("2 messages · shared on 2026-12-20"));
        assert!(html.contains("Shared by patele"));
        assert!(html.contains("patele share"));
        assert!(!html.contains("条消息"));
        assert!(!html.contains("由 patele 分享"));
    }
}
