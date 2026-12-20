//! V0.3.2 F52 — JSON API parity layer.
//!
//! Exposes JSON endpoints that mirror the data the V0.3 askama HTML
//! views used to render. The SPA (F54+) consumes these directly;
//! V0.3.2 F59 retired the HTML routes (now 301-redirect into `/app/...`).
//!
//! Endpoints:
//!
//! - `GET /api/v1/projects` → `Vec<DashboardRow>`.
//! - `GET /api/v1/projects/{slug}` → [`ProjectSummary`].
//! - `GET /api/v1/projects/{slug}/sessions/{sid}` → [`SessionDetail`].
//! - `GET /api/v1/auth/token` → `{"wire_token": "patele:<hex>" | null}`.
//!
//! The composite DTOs (`ProjectSummary` / `SessionDetail` /
//! [`AuthToken`]) are defined here. `auth_wire_token` is syntactically
//! impossible to leak from the project / session JSON (the field does
//! not exist on the DTOs; auth state lives behind `/api/v1/auth/token`).
//!
//! Auth: this module merges into [`super::stateful_router`] so the
//! existing `auth_layer` middleware in `lib::router_with_state`
//! applies for free — no separate gate.

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use chrono::Utc;
use patele_core::{
    cost_history_buckets, ActiveSessionInfo, ArtifactQueueEntry, CostHistoryBucket, ProjectState,
    TeamKind, WorkflowSummary,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::queries::{
    events_to_rows, outbox_rows, recent_event_summary, DEFAULT_OUTBOX_LIMIT,
    PROJECT_EVENT_DISPLAY_LIMIT, STATUS_EVENT_LIMIT,
};
use crate::state::AppState;
use crate::status::status_badge;
use crate::views::{DashboardRow, EventRow, HarnessSnapshotView, OutboxRow};

/// JSON returned by `GET /api/v1/projects/{slug}`.
///
/// Two deliberate shape choices vs. the V0.3 (retired) askama project
/// template payload:
///
/// 1. `state_json_pretty: String` → `state: serde_json::Value` — the
///    SPA picks its own formatting; pretty-printing is presentation.
/// 2. `auth_wire_token` / `auth_enabled` are **not** on this struct.
///    Tokens belong on `/api/v1/auth/token` (single explicit endpoint)
///    so listing API responses cannot leak them.
///
/// V0.4.0 F67: `current_phase` and `decision_candidates` removed —
/// phase machinery was retired in F60. The new `workflow_summary`
/// field replaces both (the SPA wires it in F68; current Rust
/// callers leave it `None` for legacy projects without a
/// workflow.yaml).
#[derive(Serialize)]
pub struct ProjectSummary {
    pub slug: String,
    pub team: String,
    pub kind: String,
    pub badge_class: &'static str,
    pub badge_label: &'static str,
    pub cost_label: String,
    pub created_at: String,
    pub state: serde_json::Value,
    pub events: Vec<EventRow>,
    pub outbox: Vec<OutboxRow>,
    pub workflow_summary: Option<WorkflowSummary>,
    /// V0.6.0 Wave 3 F112 — per-vendor 24h cost breakdown
    /// (`{"pi": <f64>}`). Pre-V0.6 `agent_done`
    /// events lacked a `vendor` field and contribute only to the
    /// aggregate `cost_label`; this map is empty when the project
    /// hasn't run any V0.6+ vendor-tagged turns yet.
    #[serde(default)]
    pub cost_24h_by_vendor: std::collections::BTreeMap<String, f64>,
}

/// JSON returned by `GET /api/v1/projects/{slug}/sessions/{sid}`.
///
/// Shape matches the V0.3 (retired) askama session template payload
/// minus the auth fields (same rationale as [`ProjectSummary`]).
///
/// V0.4.0 F67: `decision_candidates` removed — phase decision graph
/// was retired in F60.
#[derive(Serialize)]
pub struct SessionDetail {
    pub slug: String,
    pub sid: String,
    pub team: String,
    pub kind: String,
    pub harness: String,
    pub harness_class: &'static str,
    pub tmux_session: String,
    pub started_at: String,
    pub status_class: &'static str,
    pub status_label: &'static str,
    pub cost_label: String,
    pub events: Vec<EventRow>,
    pub outbox: Vec<OutboxRow>,
    pub harness_snapshot: Option<HarnessSnapshotView>,
}

/// JSON returned by `GET /api/v1/auth/token`.
///
/// `wire_token` is `Some("patele:<hex>")` when auth is enabled; `null`
/// when the server runs with auth disabled (loopback default /
/// `--no-auth`). The SPA uses this to decide whether the token-entry
/// flow is required before fetching protected resources.
#[derive(Serialize, ToSchema)]
pub struct AuthToken {
    pub wire_token: Option<String>,
}

/// `GET /api/v1/projects` → dashboard rows.
#[utoipa::path(
    get,
    path = "/api/v1/projects",
    tag = "projects",
    responses(
        (status = 200, description = "Registered projects (dashboard rows)", body = Vec<DashboardRow>),
        (status = 500, description = "Project collect failed"),
    ),
)]
pub(crate) async fn handle_projects(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    headers: HeaderMap,
) -> Response {
    match build_projects(&app, &identity) {
        Ok(mut rows) => {
            let version = app.progress_projection.snapshot_version();
            for row in &mut rows {
                row.version = version;
            }
            let etag = snapshot_etag("projects", version, &rows);
            snapshot_response(Json(rows).into_response(), etag, &headers)
        }
        Err(err) => {
            tracing::error!(?err, "GET /api/v1/projects build failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response()
        }
    }
}

pub(crate) fn snapshot_response(
    mut response: Response,
    etag: Option<String>,
    headers: &HeaderMap,
) -> Response {
    let Some(etag) = etag else {
        return response;
    };
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                candidate
                    .trim()
                    .strip_prefix("W/")
                    .unwrap_or(candidate.trim())
                    == etag
            })
        })
    {
        response = StatusCode::NOT_MODIFIED.into_response();
    }
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
}

/// ETags include the monotonic projection revision and a digest of the exact
/// response payload. The digest is load-bearing: status/project rows also
/// contain live registry and host-health state that can change without a
/// progress ingest, so a bare projection counter could return a false 304.
pub(crate) fn snapshot_etag<T: Serialize>(
    kind: &str,
    version: Option<u64>,
    value: &T,
) -> Option<String> {
    let version = version?;
    let body = serde_json::to_vec(value).ok()?;
    let digest = Sha256::digest(body);
    Some(format!("\"{kind}-{version}-{digest:x}\""))
}

/// Username whose per-user workspace directory governs `identity`.
///
/// Members resolve through their tenant record (`identity.id` → handle); the
/// admin uses the admin account's handle, falling back to `admin`. `None` for
/// a missing tenant record (fail closed for members).
pub(crate) fn workspace_username_for_identity(
    app: &AppState,
    identity: &crate::auth::Identity,
) -> Option<String> {
    let reg = patele_core::tenants::TenantRegistry::load(&app.paths.users_dir());
    if identity.is_admin {
        Some(
            reg.list()
                .iter()
                .find(|t| t.role == patele_core::tenants::UserRole::Admin)
                .map(|t| t.handle.clone())
                .unwrap_or_else(|| "admin".to_string()),
        )
    } else {
        reg.by_id(&identity.id).map(|t| t.handle.clone())
    }
}

/// Central project visibility policy used by every listing and ACL gate.
///
/// - Owner visibility is required first (`user:<id>` / admin pool).
/// - A member may additionally only see projects whose canonical directory is
///   inside `<workspace_root>/<their username>/` (symlink/`..` escapes fail).
/// - The admin may see its own pool plus explicitly added external workspaces
///   (their path + metadata live in `config.yaml` and `.patele/state.json`).
pub(crate) fn project_visible_to_identity(
    app: &AppState,
    identity: &crate::auth::Identity,
    username: Option<&str>,
    state: &ProjectState,
    path: &std::path::Path,
) -> bool {
    if !identity.can_see_owner(state.owner.as_deref()) {
        return false;
    }
    if identity.is_admin {
        return true;
    }
    username.is_some_and(|name| {
        patele_core::workspaces::is_within_user_workspace(&app.paths, name, path)
    })
}

/// Load the caller's workspace username and apply [`project_visible_to_identity`].
pub(crate) fn project_visible(
    app: &AppState,
    identity: &crate::auth::Identity,
    state: &ProjectState,
    path: &std::path::Path,
) -> bool {
    let username = workspace_username_for_identity(app, identity);
    project_visible_to_identity(app, identity, username.as_deref(), state, path)
}

fn build_projects(
    app: &AppState,
    identity: &crate::auth::Identity,
) -> anyhow::Result<Vec<DashboardRow>> {
    let summaries = patele_core::collect_projects(&app.paths)?;
    let config = patele_core::config::load(&app.paths.root).unwrap_or_default();
    let hosts =
        patele_core::HostRegistry::load(&app.paths.host_registry_path()).unwrap_or_default();
    let workspace_user = workspace_username_for_identity(app, identity);
    let mut rows = Vec::with_capacity(summaries.len());
    for s in summaries {
        // Per-user project isolation: owner + (for members) canonical workspace
        // path containment under <workspace_root>/<username>/.
        let project_dir = app.paths.project_dir(&s.state.slug);
        if !project_visible_to_identity(
            app,
            identity,
            workspace_user.as_deref(),
            &s.state,
            &project_dir,
        ) {
            continue;
        }
        let projection = app.progress_projection.project_snapshot(&s.state.slug);
        let events = projection.recent_events(STATUS_EVENT_LIMIT);
        let badge = status_badge(&s.state, &events, s.stall_silent_seconds);
        let last_event_label = match s.state.last_progress_event_at {
            Some(ts) => recent_event_summary(ts, s.stall_silent_seconds),
            None => "—".to_string(),
        };
        // V0.4.6 F91 — dashboard cost column reads `cost_total_usd`
        // from `cost_summary` (progress.jsonl agent_done events; the live-job probe folds to 0.0)
        // instead of the now-frozen `state.cost_used_usd`. A missing
        // progress file folds to 0.00 — same shape pre-F91 fresh
        // projects displayed.
        let cost_total = projection.cost.cost_total_usd;
        let host = config
            .projects
            .iter()
            .find(|entry| entry.slug == s.state.slug)
            .map(|entry| entry.host.as_str())
            .filter(|host| !host.is_empty())
            .unwrap_or(patele_core::LOCAL_HOST)
            .to_string();
        let host_online = host == patele_core::LOCAL_HOST
            || hosts
                .get(&host)
                .is_some_and(|record| record.is_online(patele_core::DEFAULT_HEARTBEAT_TTL_SECS));
        rows.push(DashboardRow {
            version: None,
            slug: s.state.slug.clone(),
            // The real working-tree dir (config-registry resolved) so the SPA can
            // show it next to the slug — disambiguates an auto-appended slug.
            path: project_dir.display().to_string(),
            host,
            host_online,
            team: s.state.team.clone(),
            kind: team_kind_label(s.state.team_kind).to_string(),
            last_event_label,
            badge_class: badge.css_class(),
            badge_label: badge.label(),
            cost_label: format!("{:.2}", cost_total),
            broken: false,
            // v0.8.24 Q7 — read-only branch dimension (None hides it).
            current_branch: patele_core::read_current_branch(&project_dir),
        });
    }
    // Admin-only: surface ORPHANED registrations — slugs in `config.yaml` whose
    // `.patele/state.json` is gone, which `collect_projects` silently skips (and
    // which `can_see_project` therefore 403s for everyone). Flag them `broken`
    // so the web can list + deregister them. The owner is unknowable (it lived
    // in the now-missing state.json), so a tenant must never see them — only the
    // admin, matching the orphan branch of `can_see_project`.
    if identity.is_admin {
        {
            let seen: std::collections::HashSet<String> =
                rows.iter().map(|r| r.slug.clone()).collect();
            for entry in &config.projects {
                if seen.contains(&entry.slug) {
                    continue;
                }
                // Only genuinely-orphaned entries (no state.json) — a healthy
                // project would already be in `rows` (admin sees all).
                if entry.path.join(".patele").join("state.json").exists() {
                    continue;
                }
                rows.push(DashboardRow {
                    version: None,
                    slug: entry.slug.clone(),
                    path: entry.path.display().to_string(),
                    host: if entry.host.is_empty() {
                        patele_core::LOCAL_HOST.to_string()
                    } else {
                        entry.host.clone()
                    },
                    host_online: entry.host.is_empty()
                        || entry.host == patele_core::LOCAL_HOST
                        || hosts.get(&entry.host).is_some_and(|record| {
                            record.is_online(patele_core::DEFAULT_HEARTBEAT_TTL_SECS)
                        }),
                    team: String::new(),
                    kind: String::new(),
                    last_event_label: "—".to_string(),
                    badge_class: "terminal",
                    badge_label: "broken",
                    cost_label: "0.00".to_string(),
                    broken: true,
                    current_branch: None,
                });
            }
        }
    }
    Ok(rows)
}

/// `GET /api/v1/me` response — the authenticated caller's identity, so the SPA
/// keeps user management and global IM credentials admin-only while rendering
/// all shared/project-scoped surfaces for tenants.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeResponse {
    /// `"admin"` for the owner (bootstrap token), else the tenant id.
    pub id: String,
    /// Display handle: `"owner"` for the admin, else the tenant's handle.
    pub handle: String,
    pub is_admin: bool,
}

/// `GET /api/v1/me` — who am I? Lets the SPA branch the UI by identity.
#[utoipa::path(
    get,
    path = "/api/v1/me",
    tag = "status",
    responses((status = 200, description = "The caller's identity", body = MeResponse)),
)]
pub(crate) async fn handle_me(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> impl IntoResponse {
    let handle = if identity.is_admin {
        "owner".to_string()
    } else {
        patele_core::tenants::TenantRegistry::load(&app.paths.users_dir())
            .by_id(&identity.id)
            .map(|t| t.handle.clone())
            .unwrap_or_else(|| identity.id.clone())
    };
    Json(MeResponse {
        id: identity.id.clone(),
        handle,
        is_admin: identity.is_admin,
    })
}

/// `POST /api/v1/me/reset-token` — rotate the caller's own web token. The
/// admin token is atomically rewritten then swapped into live [`AuthState`];
/// a tenant token is atomically persisted through
/// [`patele_core::tenants::TenantRegistry`] and is
/// picked up by auth's per-request registry read. In both cases the response
/// is the only reveal of the new token and the old token dies immediately.
/// 400 when auth is disabled (loopback — there is no token in use).
///
/// Note (Bearer re-mint interaction): when the caller had no valid cookie and
/// authenticated with Bearer, `auth_layer` may Set-Cookie the **old** bare
/// hex on this response (it re-mints from the request Bearer before the
/// handler's rotate is visible). The SPA must replace localStorage with the
/// returned `wire_token`; the next REST call re-mints a cookie from the new
/// hex. Do not treat the Set-Cookie on this response as authoritative.
#[utoipa::path(
    post,
    path = "/api/v1/me/reset-token",
    tag = "auth",
    responses(
        (status = 200, description = "Rotated; `{wire_token: \"patele:<hex>\"}` — the ONLY reveal of the new token", body = AuthToken),
        (status = 400, description = "Auth disabled (no token in use)"),
    ),
)]
pub(crate) async fn handle_reset_token(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> Response {
    if !app.auth.enabled {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "auth is disabled (loopback / --no-auth) — no web token in use"
            })),
        )
            .into_response();
    }
    if !identity.is_admin {
        let users_dir = app.paths.users_dir();
        let tenant_id = identity.id.clone();
        let write = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<String>> {
            let mut registry = patele_core::tenants::TenantRegistry::load(&users_dir);
            let Some(new_hex) = registry.rotate_token(&tenant_id) else {
                return Ok(None);
            };
            registry.save(&users_dir)?;
            Ok(Some(new_hex))
        })
        .await;
        return match write {
            Ok(Ok(Some(new_hex))) => Json(AuthToken {
                wire_token: Some(format!("{}{new_hex}", crate::auth::TOKEN_PREFIX)),
            })
            .into_response(),
            Ok(Ok(None)) => (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "tenant identity no longer exists"})),
            )
                .into_response(),
            Ok(Err(err)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("persist tenant token: {err}")})),
            )
                .into_response(),
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("worker: {err}")})),
            )
                .into_response(),
        };
    }
    // Mint a fresh 32-byte token + atomic overwrite of the token file
    // (`token::rotate_token` — same generator/mode as the bootstrap file).
    let path = app.paths.web_token_path();
    let write = tokio::task::spawn_blocking(move || crate::token::rotate_token(&path)).await;
    match write {
        Ok(Ok(new_hex)) => {
            // Persisted — now flip the live gate (old token dies here).
            app.auth.rotate(new_hex.clone());
            Json(AuthToken {
                wire_token: Some(format!("{}{new_hex}", crate::auth::TOKEN_PREFIX)),
            })
            .into_response()
        }
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("persist web-token: {err}")})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("worker: {err}")})),
        )
            .into_response(),
    }
}

/// v0.8.18 档1 — whether `identity` may see project `slug`. Project is the unit
/// of ownership; a session's visibility derives from its project's. Reads the
/// project's `state.json` owner and delegates to [`Identity::can_see_owner`]:
/// the operator/admin sees its own + unowned + IM-owned projects but NOT a
/// per-user tenant's (`user:<id>`); a tenant sees only one it owns. A
/// missing/unreadable project (orphaned registration) is visible ONLY to the
/// admin, so it can be deregistered/cleaned from the web. The single source the
/// session endpoints consult to scope by project.
pub(crate) fn can_see_project(
    app: &AppState,
    identity: &crate::auth::Identity,
    slug: &str,
) -> bool {
    match ProjectState::load(&app.paths.project_state(slug)) {
        Ok(state) => {
            let project_dir = app.paths.project_dir(slug);
            project_visible(app, identity, &state, &project_dir)
        }
        // state.json is gone. Under multi-tenant auth, allow the admin ONLY for
        // a genuine ORPHAN (still registered in config.yaml, state.json gone) so
        // it can be deregistered via DELETE; deny a never-registered "ghost" for
        // everyone so the ACL layer 404s instead of letting session APIs reach
        // the gateway on a non-existent project (a ghost would otherwise 200-`[]`
        // on GET, 500 on POST). In open / single-user mode (auth disabled) the
        // ACL is permissive — the handler / gateway decides (it may create the
        // project on demand) — so don't 404 a not-yet-registered slug there.
        // Tenants always fail closed. The DELETE handler is config-only.
        Err(_) => identity.is_admin && (!app.auth.enabled || slug_is_registered(app, slug)),
    }
}

/// Whether `slug` is registered in `config.yaml`, independent of whether its
/// `.patele/state.json` still loads. Tells an orphaned registration (present in
/// config, state.json gone) apart from a never-registered "ghost" slug in
/// [`can_see_project`].
fn slug_is_registered(app: &AppState, slug: &str) -> bool {
    patele_core::config::load(&app.paths.root)
        .map(|cfg| cfg.projects.iter().any(|p| p.slug == slug))
        .unwrap_or(false)
}

/// `GET /api/v1/projects/{slug}` → project detail summary.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}",
    tag = "projects",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Project summary `{slug, team, kind, state, events, outbox, workflow_summary, ...}`", body = serde_json::Value),
        (status = 404, description = "Unknown project"),
        (status = 500, description = "state.json load failed"),
    ),
)]
pub(crate) async fn handle_project(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let state_path = app.paths.project_state(&slug);
    if !state_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    let state = match ProjectState::load(&state_path) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(slug, error = %err, "GET /api/v1/projects/{{slug}} load failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("state.json load failed for {slug}: {err}")
                })),
            )
                .into_response();
        }
    };

    // Per-user isolation: owner + canonical workspace containment for members.
    // 404 (not 403) so an inaccessible slug's existence isn't revealed.
    let project_dir = app.paths.project_dir(&slug);
    if !project_visible(&app, &identity, &state, &project_dir) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }

    let projection = app.progress_projection.project_snapshot(&slug);
    let status_events = projection.recent_events(STATUS_EVENT_LIMIT);
    let display_start = status_events
        .len()
        .saturating_sub(PROJECT_EVENT_DISPLAY_LIMIT);
    let event_rows = events_to_rows(&status_events[display_start..]);
    let outbox = outbox_rows(&app.paths, &slug, DEFAULT_OUTBOX_LIMIT);
    let silent = state
        .last_progress_event_at
        .map(|t| Utc::now().signed_duration_since(t).num_seconds().max(0) as u64)
        .unwrap_or(0);
    let badge = status_badge(&state, &status_events, silent);

    let state_value = match serde_json::to_value(&state) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(slug, error = %err, "state serialize failed");
            serde_json::Value::Null
        }
    };

    let workflow_summary = match patele_core::workflow_summary_from_events(
        &slug,
        &app.paths,
        &projection.workflow_events,
    ) {
        Ok(s) => Some(s),
        Err(err) => {
            tracing::warn!(slug, error = %err, "workflow_summary build failed");
            None
        }
    };

    // V0.4.6 F91 — cost_label sources `cost_total_usd` from
    // `cost_summary` (progress.jsonl + live state.json). Pre-F91 this
    // line read `state.cost_used_usd`, which is now frozen.
    // V0.6.0 Wave 3 F112 — also surface `cost_24h_by_vendor` to drive
    // the SPA's per-vendor split and `/patele-advise` UI.
    let cost = projection.cost;
    let cost_total = cost.cost_total_usd;
    let cost_24h_by_vendor = cost.cost_24h_by_vendor.clone();
    let summary = ProjectSummary {
        slug: state.slug.clone(),
        team: state.team.clone(),
        kind: team_kind_label(state.team_kind).to_string(),
        badge_class: badge.css_class(),
        badge_label: badge.label(),
        cost_label: format!("{:.2}", cost_total),
        created_at: state.created_at.to_rfc3339(),
        state: state_value,
        events: event_rows,
        outbox,
        workflow_summary,
        cost_24h_by_vendor,
    };
    Json(summary).into_response()
}

/// `GET /api/v1/projects/{slug}/sessions/{sid}` → workflow session detail.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/sessions/{sid}",
    tag = "projects",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("sid" = String, Path, description = "Workflow session id (from `agent_spawn`)"),
    ),
    responses(
        (status = 200, description = "Session detail `{slug, sid, harness, events, outbox, ...}`", body = serde_json::Value),
        (status = 404, description = "Unknown project or session"),
        (status = 500, description = "progress.jsonl read failed"),
    ),
)]
pub(crate) async fn handle_session(
    State(app): State<AppState>,
    Path((slug, sid)): Path<(String, String)>,
) -> impl IntoResponse {
    let state_path = app.paths.project_state(&slug);
    if !state_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    let state = match ProjectState::load(&state_path) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(slug, error = %err, "session: ProjectState::load failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("state.json load failed for {slug}: {err}")
                })),
            )
                .into_response();
        }
    };
    // Synthesize a SessionDetail from the `agent_spawn` event in
    // progress.jsonl so the SPA can deep-link into sessions.
    build_workflow_session_detail(&app, &state, &slug, &sid)
}

/// Build a SessionDetail for a workflow/multi_workflow project session.
/// Sources:
///
/// - progress.jsonl `agent_spawn` event for `<sid>` provides `role` +
///   `started_at`.
/// - The live `active_sessions` row (when the session is still open)
///   provides the cost label.
///
/// `harness_snapshot` is left `null` — workflow projects don't write
/// the F90 mirror file, and the SPA hides the HarnessPanel + terminal
/// mount for workflow sessions. Outbox / event rows come from the
/// project-wide progress.jsonl, filtered down to entries carrying the
/// matching `session_id`.
fn build_workflow_session_detail(
    app: &AppState,
    state: &ProjectState,
    slug: &str,
    sid: &str,
) -> axum::response::Response {
    let progress_path = app.paths.progress_jsonl(slug);
    if !progress_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("session not found: {slug}/{sid}")
            })),
        )
            .into_response();
    }
    let events: Vec<serde_json::Value> =
        match patele_core::progress::read_all_events(&progress_path) {
            Ok(events) => events,
            Err(err) => {
                tracing::error!(slug, sid, %err, "workflow session: progress.jsonl read failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("progress.jsonl read failed for {slug}: {err}")
                    })),
                )
                    .into_response();
            }
        };

    // Find the `agent_spawn` event for <sid>. If we can't find one,
    // 404 — synthesising a SessionDetail from later events would lose
    // the role / started_at anchor the SPA expects.
    let Some(spawn) = events.iter().find(|e| {
        e.get("event").and_then(|s| s.as_str()) == Some("agent_spawn")
            && e.get("session_id").and_then(|s| s.as_str()) == Some(sid)
    }) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("session not found: {slug}/{sid}")
            })),
        )
            .into_response();
    };
    let role = spawn
        .get("role")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let started_at = spawn
        .get("ts")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();

    // Re-use the active_sessions row for this session when it is still
    // open; it sources the cost label and the live/done badge.
    let live = patele_core::active_sessions(slug, &app.paths)
        .ok()
        .and_then(|rows| rows.into_iter().find(|r| r.session_id == sid));
    let cost_label = live
        .as_ref()
        .map(|r| format!("{:.2}", r.cost_usd))
        .unwrap_or_else(|| "0.00".to_string());
    // `tmux_session` is the project-level session (workflow project
    // shares one tmux session across spawns). `harness` is "pi" (the
    // sole harness), suffixed with the workflow role when present.
    let tmux_session = state.tmux_session.clone();

    // Filter events down to those carrying this session_id (covers
    // agent_spawn / agent_done / any optional ad-hoc events that
    // happen to be sid-scoped). Returns the project tail when no
    // sid-scoped rows exist so the SPA's EventsLive isn't empty.
    let sid_events: Vec<serde_json::Value> = events
        .iter()
        .filter(|e| e.get("session_id").and_then(|s| s.as_str()) == Some(sid))
        .cloned()
        .collect();
    let event_rows = if sid_events.is_empty() {
        events_to_rows(&events[events.len().saturating_sub(PROJECT_EVENT_DISPLAY_LIMIT)..])
    } else {
        events_to_rows(&sid_events[sid_events.len().saturating_sub(PROJECT_EVENT_DISPLAY_LIMIT)..])
    };

    // Status: still-open spawn → "ok" (live); otherwise default to
    // "ok" too — workflow `agent_done.status` already maps via the
    // project-wide badge. Fine-grained per-session badging is a flex
    // feature we deliberately don't replicate here.
    let label: &'static str = if live.is_some() { "live" } else { "done" };
    let cls: &'static str = if live.is_some() {
        "badge-ok"
    } else {
        "badge-neutral"
    };

    let kind = team_kind_label(state.team_kind).to_string();
    let detail = SessionDetail {
        slug: slug.to_string(),
        sid: sid.to_string(),
        team: state.team.clone(),
        kind,
        harness: format!(
            "pi{}",
            if role.is_empty() {
                String::new()
            } else {
                format!("/{role}")
            }
        ),
        harness_class: "harness-pi",
        tmux_session,
        started_at,
        status_class: cls,
        status_label: label,
        cost_label,
        events: event_rows,
        outbox: outbox_rows(&app.paths, slug, DEFAULT_OUTBOX_LIMIT),
        harness_snapshot: None,
    };
    Json(detail).into_response()
}

/// `GET /api/v1/auth/token` → the wire token (or null when auth is off).
#[utoipa::path(
    get,
    path = "/api/v1/auth/token",
    tag = "auth",
    responses((status = 200, description = "`{wire_token: \"patele:<hex>\" | null}`", body = AuthToken)),
)]
pub(crate) async fn handle_auth_token(
    presented: Option<Extension<crate::auth::PresentedToken>>,
) -> impl IntoResponse {
    // v0.8.18 档1 — return the CALLER's OWN wire token, NEVER the admin's: a
    // tenant must not receive the bootstrap token (= privilege escalation).
    // Absent (no-auth/loopback) → null = auth not required. The SPA only reads
    // presence (`authRequired`), so this is contract-compatible.
    Json(AuthToken {
        wire_token: presented.map(|Extension(t)| t.0),
    })
}

fn team_kind_label(kind: TeamKind) -> &'static str {
    match kind {
        TeamKind::Workflow => "workflow",
        TeamKind::MultiWorkflow => "multi_workflow",
    }
}

// ---------------- V0.4.6 F90 — WorkflowView panel endpoints ----------------

/// `GET /api/v1/projects/<slug>/artifact_queue`
///
/// Response: `Vec<ArtifactQueueEntry>` — one entry per
/// `Trigger::Watch(<path>)` declared in `workflow.yaml`. Returns an
/// empty array (200 OK) for legacy projects or workflows without
/// watch triggers.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/artifact_queue",
    tag = "workflow",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Watch-trigger artifact queue entries", body = serde_json::Value),
        (status = 404, description = "Unknown project"),
        (status = 500, description = "Build failed"),
    ),
)]
pub(crate) async fn handle_artifact_queue(
    State(app): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    if !app.paths.project_state(&slug).exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    match patele_core::artifact_queue(&slug, &app.paths) {
        Ok(entries) => Json(entries).into_response(),
        Err(err) => {
            tracing::error!(slug, %err, "artifact_queue build failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response()
        }
    }
}

/// `GET /api/v1/projects/<slug>/artifact_status`
///
/// Response: `Vec<ArtifactStatusGroup>` — one entry per non-infra
/// subdir of `<project>/.patele/` containing `*.json` files with a
/// top-level string `.status` field. Counts are grouped by status
/// value. Empty result is valid (200 OK).
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/artifact_status",
    tag = "workflow",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Artifact status groups (counts by `.status`)", body = serde_json::Value),
        (status = 404, description = "Unknown project"),
        (status = 500, description = "Build failed"),
    ),
)]
pub(crate) async fn handle_artifact_status(
    State(app): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    if !app.paths.project_state(&slug).exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    match patele_core::artifact_status(&slug, &app.paths) {
        Ok(groups) => Json(groups).into_response(),
        Err(err) => {
            tracing::error!(slug, %err, "artifact_status build failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response()
        }
    }
}

/// Query parameters for `cost_history`. `window=24h` (default) or
/// `window=7d` per PRD §F90. Anything else falls back to `24h`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct CostHistoryQuery {
    #[serde(default)]
    pub window: Option<String>,
}

/// JSON payload returned by `GET /api/v1/projects/<slug>/cost_history`.
#[derive(Serialize)]
pub struct CostHistoryResponse {
    pub window: String,
    pub buckets: Vec<CostHistoryBucket>,
}

/// `GET /api/v1/projects/<slug>/cost_history?window=24h|7d`
///
/// Returns hour-bucketed `agent_done.cost_usd` totals for the given
/// rolling window. Bucket count = `window_hours`; sparse hours appear
/// with `cost_usd = 0.0` so the SPA sparkline has even x-axis spacing.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/cost_history",
    tag = "workflow",
    params(
        ("slug" = String, Path, description = "Project slug"),
        CostHistoryQuery,
    ),
    responses(
        (status = 200, description = "Hour-bucketed cost `{window, buckets[]}`", body = serde_json::Value),
        (status = 404, description = "Unknown project"),
        (status = 500, description = "Build failed"),
    ),
)]
pub(crate) async fn handle_cost_history(
    State(app): State<AppState>,
    Path(slug): Path<String>,
    Query(q): Query<CostHistoryQuery>,
) -> impl IntoResponse {
    if !app.paths.project_state(&slug).exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    let raw = q.window.as_deref().unwrap_or("24h");
    let (window_hours, normalized) = match raw {
        "7d" | "168h" => (24 * 7u32, "7d"),
        _ => (24u32, "24h"),
    };
    match cost_history_buckets(&slug, &app.paths, window_hours) {
        Ok(buckets) => Json(CostHistoryResponse {
            window: normalized.to_string(),
            buckets,
        })
        .into_response(),
        Err(err) => {
            tracing::error!(slug, %err, "cost_history build failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response()
        }
    }
}

/// `GET /api/v1/projects/<slug>/sessions/active`
///
/// Returns one entry per still-open `agent_spawn` (no matching
/// `agent_done`), decorated with `state.json` live data (cwd, cost).
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/sessions/active",
    tag = "workflow",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Still-open `agent_spawn` sessions (live cost/cwd)", body = serde_json::Value),
        (status = 404, description = "Unknown project"),
        (status = 500, description = "Build failed"),
    ),
)]
pub(crate) async fn handle_active_sessions(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    // v0.8.18 档1 — per-user isolation: 404 a project the caller can't see
    // (covers both the unknown-project and the not-visible-to-tenant cases).
    if !app.paths.project_state(&slug).exists() || !can_see_project(&app, &identity, &slug) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response();
    }
    match patele_core::active_sessions(&slug, &app.paths) {
        Ok(sessions) => Json(sessions).into_response(),
        Err(err) => {
            tracing::error!(slug, %err, "active_sessions build failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response()
        }
    }
}

/// V0.5.1 F103a — aggregate active sessions row decorated with the
/// owning project slug. Shape on the wire is
/// `ActiveSessionInfo & { slug: String }` flattened, so the SPA can
/// route directly to `/p/<slug>/s/<session_id>` without a second
/// lookup.
#[derive(Serialize)]
pub struct ActiveSessionWithSlug {
    pub slug: String,
    #[serde(flatten)]
    pub session: ActiveSessionInfo,
}

/// `GET /api/v1/sessions/active`
///
/// V0.5.1 F103a — flattens [`patele_core::active_sessions`] across
/// every registered project so the SPA's `/sessions` top-level tab
/// can render one global card list without coordinating per-project
/// fetches. Per-project errors are logged (`tracing::warn`) but do
/// not fail the request — the response carries every project's rows
/// that loaded successfully.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/active",
    tag = "sessions",
    responses(
        (status = 200, description = "Active sessions across every project, each carrying its `slug`", body = serde_json::Value),
        (status = 500, description = "collect_projects failed"),
    ),
)]
pub(crate) async fn handle_active_sessions_aggregate(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> impl IntoResponse {
    let summaries = match patele_core::collect_projects(&app.paths) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(?err, "GET /api/v1/sessions/active collect_projects failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{err}")})),
            )
                .into_response();
        }
    };
    let mut out: Vec<ActiveSessionWithSlug> = Vec::new();
    let workspace_user = workspace_username_for_identity(&app, &identity);
    for s in summaries {
        // This aggregate spans ALL projects, so apply the same owner +
        // workspace-containment policy as GET /projects.
        let project_dir = app.paths.project_dir(&s.state.slug);
        if !project_visible_to_identity(
            &app,
            &identity,
            workspace_user.as_deref(),
            &s.state,
            &project_dir,
        ) {
            continue;
        }
        let slug = s.state.slug;
        match patele_core::active_sessions(&slug, &app.paths) {
            Ok(rows) => {
                for r in rows {
                    out.push(ActiveSessionWithSlug {
                        slug: slug.clone(),
                        session: r,
                    });
                }
            }
            Err(err) => {
                tracing::warn!(
                    slug = %slug,
                    %err,
                    "aggregate active_sessions: per-project build failed",
                );
            }
        }
    }
    Json(out).into_response()
}

// Silence "unused" lint while the imports are kept in scope for
// downstream consumers (the SPA-side shapes mirror these structs 1:1
// in `crates/patele-web/web/src/lib/workflowPanels.ts`).
#[allow(dead_code)]
fn _workflow_panel_dto_anchor(
    _a: ArtifactQueueEntry,
    _b: ActiveSessionInfo,
    _c: CostHistoryBucket,
) {
}
