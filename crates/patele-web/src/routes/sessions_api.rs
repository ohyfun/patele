//! v0.8.6 W5b ResSessions — session resource endpoints over the gateway spine.
//!
//! These are the network face of the live IM gateway's session lifecycle
//! (the W5b spine: [`patele_im::gateway::Gateway::session_views`],
//! [`patele_im::gateway::Gateway::create_session_api`] and
//! [`patele_im::gateway::Gateway::submit_to_sid`]). The web server runs
//! in the same daemon
//! process that owns the in-memory `s{n}` session map, so when a gateway
//! is attached ([`AppState::gateway`] = `Some`) these endpoints drive it
//! directly under its `Mutex`.
//!
//! Routes (all `/api/v1`, behind the shared `auth_layer`):
//!
//! - `GET    /api/v1/projects/{slug}/sessions`        → `[SessionView]` for the slug
//! - `POST   /api/v1/projects/{slug}/sessions`        → create → 201 `{sid}`
//! - `GET    /api/v1/sessions/{sid}`                  → `{sid, events}` history
//! - `POST   /api/v1/sessions/{sid}/turn`             → submit → 202 `{accepted:true}`
//! - `GET    /api/v1/sessions/{sid}/events`           → SSE (filtered by `sid`)
//! - `POST   /api/v1/sessions/{sid}/interrupt`        → interrupt running turn → 200 `{interrupted:true}`
//!
//! **No-gateway contract (locked W5b)**: the standalone "internal web"
//! path runs without a daemon gateway ([`AppState::gateway`] = `None`).
//! Every session endpoint then returns **503** — there is no live session
//! map to act on. The 503 short-circuit is the first thing each handler
//! checks.
//!
//! **SSE filter key (cross-stage from the spine)**: a per-session SSE
//! handler keeps only events whose `sid` matches its target. Every
//! web-API session shares `chat_id == "web-api"`, so filtering MUST be on
//! the `sid` field — never `chat_id`. The event source is the **gateway's
//! own event stream** ([`patele_im::gateway::Gateway::subscribe_events`]),
//! a broadcast tee of every [`GatewayEvent`]
//! the gateway emits (pump answers + progress, turn-timeout, choice prompts).
//! Each event tied to a tracked session carries `sid == Some("s{n}")`, so
//! this handler keeps the ones whose `sid` matches its target and drops the
//! rest. (The earlier file-watcher `EventBus` source only ever saw flat
//! `<slug>.jsonl` progress with `sid == None`, so a real session got nothing
//! but keep-alives — fix #2.)
//!
//! **History**: the gateway keeps no in-memory transcript, so the history
//! endpoint tails the per-session source on disk. The gateway session id
//! (`s{n}`) never appears in the flat `<slug>.jsonl` progress, so the
//! handler resolves `sid → {project_dir, sid, …}` via
//! [`Gateway::session_resolve`](patele_im::gateway::Gateway::session_resolve)
//! (under the gateway lock, which it drops before the blocking fs read)
//! then tails the patele-owned mirror
//! `<project_dir>/.patele/chat/<sid>/turns.jsonl` via the shared journal facade.
//! v0.8.8 F1 — the mirror is keyed by the session **sid**, not the role, so
//! two same-role sessions have independent histories (no cross-bleed). It is
//! best-effort: an empty `events` array is a valid 200 when nothing has been
//! written yet. A `sid` unknown to the gateway is a 404.

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension, Json,
};
use futures::stream::StreamExt;
use patele_harness::execution::turns_mirror::{turns_jsonl_path, TurnRecord};
use patele_harness::{AgentVendor, PermissionMode, SessionProtocol};
use patele_im::gateway::{GatewayEvent, SessionView};
use serde::Deserialize;
use serde_json::json;
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};
use utoipa::ToSchema;

use super::actions::{FormOrJson, InputMode};
use crate::state::AppState;

#[derive(Debug, Default)]
struct RemovedHostField(bool);

impl<'de> Deserialize<'de> for RemovedHostField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self(true))
    }
}

/// Keep-alive cadence for the per-session SSE stream. Mirrors
/// [`super::sse`]'s 15s contract (its constant is private; we restate it
/// to keep the same reverse-proxy idle-timeout defeat).
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// 503 body for the no-gateway (standalone internal-web) path. Returned
/// by every session endpoint when [`AppState::gateway`] is `None`.
pub(crate) fn no_gateway() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "no live gateway: session API unavailable on standalone web"})),
    )
        .into_response()
}

/// 404 body for a `sid` the gateway does not track.
pub(super) fn unknown_session(sid: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": format!("unknown session: {sid}")})),
    )
        .into_response()
}

/// Map a wire vendor token (`"pi-bolt"` / `"pi"`, case-insensitive) to the
/// harness [`AgentVendor`]. The web layer owns this mapping so it never
/// depends on the gateway's private `parse_vendor` (the spine note: "map its
/// own request string to AgentVendor before calling create_session_api").
fn parse_vendor(raw: &str) -> Result<AgentVendor, String> {
    AgentVendor::parse_wire(raw).ok_or_else(|| {
        format!(
            "unknown vendor: {} (expected pi-bolt or pi)",
            raw.trim().to_ascii_lowercase()
        )
    })
}

/// `GET /api/v1/projects/{slug}/sessions`
///
/// 200 `[{sid, project, role, vendor, current, status}]` — the gateway's
/// [`SessionView`](patele_im::gateway::SessionView)s filtered to this
/// project. Empty array when the project has no live sessions. 503 with no
/// gateway.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/sessions",
    tag = "sessions",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Live sessions `[{sid, project, role, vendor, permission_mode, current, status}]`", body = serde_json::Value),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_list_sessions(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(slug): Path<String>,
) -> Response {
    // v0.8.18 档1 — session visibility derives from the project (project is the
    // unit of ownership): if you can't see the project, you see none of its
    // sessions. 404 (not 403) so an unowned slug isn't revealed.
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    Json(live_session_views(&app, gw, &slug).await).into_response()
}

/// One project's live session rows (the body shared by `GET
/// /projects/{slug}/sessions` and `GET /api/v1/rail`).
pub(crate) async fn live_session_views(
    app: &AppState,
    gw: &Arc<tokio::sync::Mutex<patele_im::gateway::Gateway>>,
    slug: &str,
) -> Vec<patele_im::gateway::SessionView> {
    // session_views() is catalog-backed and live_turns() is process state:
    // both are pure in-memory snapshots while the gateway lock is held.
    // `session_dirs` is the same lookup, resolved under the SAME guard so the
    // context read below needs no second lock hold.
    let (mut views, live_turns, session_dirs) = {
        let guard = patele_im::latency::gateway_lock(gw, "web.sessions.list").await;
        // Pull a rename typed in the Pi CLI (`session_info`) into each live
        // session's meta before the rows are built, so the rail and the
        // session header show the same name Pi does.
        guard.reconcile_session_titles(slug);
        let views = guard
            .session_views()
            .into_iter()
            .filter(|v| v.project == slug)
            .collect::<Vec<_>>();
        let dirs = views
            .iter()
            .filter_map(|v| {
                guard
                    .session_resolve_any(&v.sid)
                    .map(|r| (v.sid.clone(), r.project_dir))
            })
            .collect::<std::collections::HashMap<_, _>>();
        (views, guard.live_turns(), dirs)
    };
    apply_progress_activity_status(&app.progress_projection, slug, &mut views, &live_turns);
    // Context headroom is a per-row `turns.jsonl` tail read, so it is paid only
    // for the rows this project actually emits — never for the whole fleet.
    // Same reader the MCP roster uses, so the two surfaces cannot disagree.
    for view in &mut views {
        view.context_pct = session_dirs
            .get(&view.sid)
            .and_then(|dir| patele_im::delegation::latest_context_pct(dir, &view.sid));
    }
    views
}

/// 404 for a project the caller can't see (per-user isolation; 404 not 403 so
/// an unowned slug's existence isn't revealed).
pub(crate) fn project_not_visible(slug: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": format!("project not found: {slug}")})),
    )
        .into_response()
}

/// v0.8.18 档1 — gate a by-`sid` endpoint by the session's PROJECT (project is
/// the unit of ownership; a session inherits its project's owner). Resolves
/// `sid` → project via the gateway (live map first, then a stopped session's
/// on-disk `meta.json`), then checks the caller may see it. Returns `Some(404)`
/// when the sid is unknown OR its project isn't visible (the two are
/// indistinguishable, so sids in other users' projects can't be probed).
/// `None` = allowed (no-gateway → the handler does its own check, or a visible
/// project). Resolving *stopped* sessions here (not just live ones) lets an
/// authorised caller reach a since-evicted session so the turn handler can
/// cold-resume it (resume-by-sid) instead of 404-ing.
///
/// Cross-user fix (2026-07-28) — the gate runs for the ADMIN too. It used to short-circuit on
/// `is_admin`, which contradicted the very policy it delegates to:
/// `can_see_owner` deliberately keeps the admin OUT of a tenant's projects
/// (`/api/v1/projects/<tenant-slug>/…` 404s), yet every by-sid door
/// (`GET /sessions/{sid}`, `/status`, `/events`, `POST /turn`, …)
/// stayed wide open on the same resources. One door, one policy.
pub(super) async fn gate_sid(
    app: &AppState,
    identity: &crate::auth::Identity,
    sid: &str,
) -> Option<Response> {
    // A session id is always `s<N>`; anything else can never resolve, and
    // letting the gateway probe every project's disk under its lock for a
    // garbage id turns a trivial request into a serialized fs scan.
    if !sid.starts_with('s') || sid.len() < 2 || !sid[1..].bytes().all(|b| b.is_ascii_digit()) {
        return Some(unknown_session(sid));
    }
    // No live gateway → the handler runs its own no-gateway path; don't gate.
    let gw = app.gateway.as_ref()?;
    let project = {
        let guard = patele_im::latency::gateway_lock(gw, "web.sessions.acl").await;
        guard.project_slug_for_sid(sid)
    };
    match project {
        Some(p) if crate::routes::api_v1::can_see_project(app, identity, &p) => None,
        _ => Some(unknown_session(sid)),
    }
}

/// [`gate_sid`] + session resolution in ONE gateway lock for handlers that
/// need the resolved project dir afterwards (history). `Ok(None)` = no live
/// gateway (the caller runs its own no-gateway path).
pub(super) async fn gate_sid_resolved(
    app: &AppState,
    identity: &crate::auth::Identity,
    sid: &str,
) -> (Option<Response>, Option<patele_im::gateway::SessionResolve>) {
    if !sid.starts_with('s') || sid.len() < 2 || !sid[1..].bytes().all(|b| b.is_ascii_digit()) {
        return (Some(unknown_session(sid)), None);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return (None, None);
    };
    let resolved = {
        let guard = patele_im::latency::gateway_lock(gw, "web.sessions.acl").await;
        guard.session_resolve_any(sid)
    };
    match resolved {
        Some(resolved)
            if crate::routes::api_v1::can_see_project(app, identity, &resolved.project) =>
        {
            (None, Some(resolved))
        }
        _ => (Some(unknown_session(sid)), None),
    }
}

/// One project's activity resolver, snapshotted once and asked per session —
/// the SHARED path every web surface answers "what is this session doing"
/// through (`working|idle|stale|stuck`), so the session rail, the team graph,
/// MCP `agent_read` and a phone's `/status` card can never tell the user
/// different things about one session.
///
/// The project snapshot + its staleness baseline are computed ONCE per project
/// (they are per-project facts), which is why this is a value rather than a
/// free function: the team graph asks it for every session of a project, and
/// recomputing the baseline per row was the duplication that let the two
/// surfaces drift.
///
/// A project the catalog can't price for staleness does NOT bail out (that
/// left every row saying `"live"`, i.e. green, on a surface whose whole job is
/// to say what a session is doing): fall back to `0` silent seconds, the same
/// fallback the IM side uses.
pub(crate) struct ProjectActivity {
    snapshot: patele_im::progress_projection::ProjectProjectionSnapshot,
    silent_seconds: u64,
    now: chrono::DateTime<chrono::Utc>,
}

impl ProjectActivity {
    pub(crate) fn new(
        projection: &patele_im::progress_projection::ProgressProjection,
        slug: &str,
    ) -> Self {
        let now = chrono::Utc::now();
        let snapshot = projection.project_snapshot(slug);
        let silent_seconds = snapshot
            .last_valid
            .as_ref()
            .and_then(|event| patele_core::stall::progress_event_age_seconds(event, now))
            .unwrap_or(0);
        Self {
            snapshot,
            silent_seconds,
            now,
        }
    }

    /// The file verdict for one sid, folded with the daemon's in-flight turn
    /// when the caller holds one.
    pub(crate) fn resolve(
        &self,
        sid: &str,
        live: Option<patele_core::stall::LiveTurn>,
    ) -> patele_core::stall::ProgressActivityStatus {
        self.snapshot
            .session_activity_borrowed(sid, self.silent_seconds, live, self.now)
    }
}

/// Replace the gateway's cheap `"live"` hint on each row with its real
/// activity. `live_turns` is the daemon's in-flight-turn snapshot, taken under
/// the same lock that produced `views`; persisted activity comes from the
/// incremental projection after the lock is released.
fn apply_progress_activity_status(
    projection: &patele_im::progress_projection::ProgressProjection,
    slug: &str,
    views: &mut [SessionView],
    live_turns: &std::collections::HashMap<String, patele_core::stall::LiveTurn>,
) {
    if views.is_empty() {
        return;
    }
    let activity = ProjectActivity::new(projection, slug);
    for view in views {
        // A detached body (alive from before a daemon restart, not driven from
        // here) is neither working nor idle in the activity sense — its own
        // status word stands, so the rail can say exactly what it is.
        if view.detached.is_some() {
            continue;
        }
        let resolved = activity.resolve(&view.sid, live_turns.get(&view.sid).copied());
        view.last_activity_seconds = resolved.last_activity_seconds;
        view.status = resolved.status.activity.to_string();
    }
}

/// POST body for session creation — `vendor` (optional, defaults `pi`).
/// The deprecated `role` field is still accepted for older API callers and
/// defaults to empty (bare session reading the project instructions).
/// Accepts form or JSON via [`FormOrJson`].
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSessionForm {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub vendor: Option<String>,
    /// Accepted for backward compatibility; a pi session always runs the
    /// stream-json RPC protocol, so the value is validated but ignored.
    #[serde(default)]
    pub protocol: Option<String>,
    /// Compatibility trap only: `host` was removed from the public schema in
    /// v0.9.2 and any supplied value is rejected with a migration-free error.
    #[serde(default)]
    #[serde(rename = "host")]
    #[schema(ignore)]
    removed_host: RemovedHostField,
    /// v0.8.24 A-U3 — explicit model id for the new session; overrides the
    /// role's `model:` frontmatter. Omitted/empty → Pi's default model.
    #[serde(default)]
    pub model: Option<String>,
    /// Explicit reasoning-effort token, forwarded to Pi verbatim. Pi owns the
    /// verdict on its own values — patele never silently drops a caller's
    /// pick. Omitted/empty → Pi default. Discover the live ladder with
    /// `GET /api/v1/models`.
    #[serde(default)]
    pub effort: Option<String>,
    /// Explicit session-mode token, forwarded verbatim and validated by the
    /// Pi adapter (a non-empty unsupported value is rejected by Pi).
    #[serde(default)]
    pub mode: Option<String>,
}

/// Map the create form's model/effort into a [`SpawnTuning`] — the ONE place
/// this entry point decides what reaches the vendor, and it decides nothing:
/// both facets ride through untouched for every vendor.
///
/// `_vendor` stays in the signature deliberately: every vendor rides through
/// untouched. Empty strings normalize to `None` downstream
/// (`SpawnTuning::normalized`); an unsupported token comes back as the
/// adapter's own spawn error, which is honest feedback the caller can act on.
fn spawn_tuning_from_form(
    _vendor: AgentVendor,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
) -> patele_im::gateway::SpawnTuning {
    patele_im::gateway::SpawnTuning {
        model,
        effort,
        mode,
    }
}

/// `POST /api/v1/projects/{slug}/sessions`
///
/// Creates a new session via the spine. v0.8.8 F1 — ALWAYS mints a fresh sid
/// (no `(project, role)` dedup), so a project can run multiple same-role
/// sessions side by side. v0.8.8 F2-web — an empty `role` is a valid roleless
/// session (roleless). 201 `{sid}` on success. 400 on a bad vendor token.
/// 422 when a NAMED role has no `.claude/agents/<role>.md`
/// (a caller mistake, R-M6; an empty role is NOT this case). 503 with no
/// gateway. 500 if the gateway create fails for a genuine internal reason
/// (project not registered / adapter spawn error).
#[utoipa::path(
    post,
    path = "/api/v1/projects/{slug}/sessions",
    tag = "sessions",
    params(("slug" = String, Path, description = "Project slug")),
    request_body(content = CreateSessionForm, description = "Session to create (JSON or x-www-form-urlencoded)"),
    responses(
        (status = 201, description = "Created; `{sid}`", body = serde_json::Value),
        (status = 400, description = "Bad vendor or protocol token"),
        (status = 422, description = "Unknown NAMED role (no `.claude/agents/<role>.md`); empty role is allowed (roleless)"),
        (status = 503, description = "No live gateway (standalone web)"),
        (status = 500, description = "Gateway create failed (internal)"),
    ),
)]
pub(crate) async fn handle_create_session(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    FormOrJson(form, mode): FormOrJson<CreateSessionForm>,
) -> Response {
    let want_en = crate::routes::request_wants_english(&headers);
    let deadline = patele_im::gateway::GatewayDeadline::start();
    if form.removed_host.0 {
        return create_error(
            StatusCode::BAD_REQUEST,
            patele_im::remote_host::HOST_SPAWN_PARAM_REMOVED.to_string(),
            mode,
        );
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    // v0.8.18 档1 — can't create a session in a project you can't see (the
    // session would inherit that project's ownership).
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    // v0.8.8 F2-web — an EMPTY role is now a valid "roleless" session (bare
    // pi that self-reads the project CLAUDE.md): pass the trimmed string
    // through verbatim. The gateway's `create_session_api` accepts "" (its
    // `ensure_role_exists` short-circuits on empty), so we no longer 400 here.
    let role = form.role.trim().to_string();
    // Omitted / empty vendor ⇒ the preferred installed backend: Pi-Bolt when
    // its binary is available, else upstream Pi.
    let vendor = match form
        .vendor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(vendor_raw) => match parse_vendor(vendor_raw) {
            Ok(v) => v,
            Err(msg) => return create_error(StatusCode::BAD_REQUEST, msg, mode),
        },
        None => patele_harness::default_vendor(),
    };
    // Approval prompting was removed; new sessions always use `skip`.
    let permission_mode = PermissionMode::Skip;
    // The optional `protocol` body field is still validated so a malformed
    // value gets an honest 400, but a pi session always runs stream-json.
    if let Err(msg) = SessionProtocol::parse_opt(form.protocol.as_deref()) {
        return create_error(StatusCode::BAD_REQUEST, msg, mode);
    }
    let protocol = SessionProtocol::StreamJson;

    // v0.8.24 A-U3 — explicit model/effort from the composer menu.
    // pi-only: `tuning` is no longer mutated after creation — the baseline's
    // `tuning.claude_account = …` assignment (and its guard branch) were removed
    // together with the Pi-account field, so the binding is immutable.
    let tuning = spawn_tuning_from_form(
        vendor,
        form.model.clone(),
        form.effort.clone(),
        form.mode.clone(),
    );
    let created = patele_im::gateway::Gateway::create_session_api_tuned_shared(
        Arc::clone(gw),
        slug.clone(),
        role.clone(),
        vendor,
        permission_mode,
        protocol,
        identity.web_chat_id(),
        tuning,
        deadline,
    )
    .await;
    match created {
        Ok(created) => (StatusCode::CREATED, Json(json!({"sid": created.sid}))).into_response(),
        // v0.8.7 review-fix (R-M6) — distinguish a caller mistake (the named
        // role has no `.claude/agents/<role>.md`) from a real internal failure
        // (adapter spawn / fs error). A bad role is a client error → 422
        // Unprocessable Entity with the clear hint, NOT a 500.
        Err(err) => {
            if let Some(missing) = err.downcast_ref::<patele_im::gateway::RoleNotFound>() {
                tracing::info!(%slug, %role, "create_session_api: unknown role -> 422");
                return create_error(StatusCode::UNPROCESSABLE_ENTITY, missing.to_string(), mode);
            }
            tracing::warn!(%slug, %role, %err, "create_session_api failed");
            create_gateway_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format_create_session_error(&err, want_en),
                &err,
                mode,
            )
        }
    }
}

/// `GET /api/v1/sessions/{sid}`
///
/// History for one session. The gateway keeps no in-memory transcript, and
/// the gateway session id (`s{n}`) is *not* the `session_id` that ever
/// appears in the flat `<slug>.jsonl` progress — so we resolve the sid to
/// its `{role, project_dir}` via [`Gateway::session_resolve`] (404 if the
/// sid is unknown to the gateway) and read the patele-owned per-session
/// mirror `<project_dir>/.patele/chat/<sid>/turns.jsonl`. Best-effort:
/// returns the newest 100 turns by default and supports backwards cursor
/// pagination. `{sid, events: []}` (200) when no turn has been mirrored yet
/// (or the file read fails). 503 with no gateway.
///
/// Lock discipline: `session_resolve` is sync (no `.await`) and only clones
/// scalar fields, so we run it under the gateway guard, then **drop the
/// guard** before the blocking journal tail read.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("limit" = Option<usize>, Query, description = "Newest turns to return (default 100, maximum 1000)"),
        ("before" = Option<String>, Query, description = "Opaque byte cursor returned as `next_before`")
    ),
    responses(
        (status = 200, description = "History `{sid, events:[...], next_before, has_more}`", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_history(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Query(query): Query<SessionHistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let (denied, resolved) = gate_sid_resolved(&app, &identity, &sid).await;
    if let Some(response) = denied {
        return response;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let Some(resolved) = resolved else {
        return unknown_session(&sid);
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_HISTORY_LIMIT)
        .clamp(1, MAX_HISTORY_LIMIT);
    let before = match query.before.as_deref().map(str::parse::<u64>).transpose() {
        Ok(before) => before,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "before must be a valid history cursor"})),
            )
                .into_response();
        }
    };
    // Meta/adopt + transcript read are blocking filesystem work: keep them off
    // the async runtime worker threads.
    let cwd = resolved.project_dir.clone();
    let target_sid = resolved.sid.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let mut imported_turns = 0usize;
        if let Ok(mut meta) =
            patele_harness::execution::session_meta::read_session_meta(&cwd, &target_sid)
        {
            let report = patele_im::gateway::ensure_adopted_turns(&cwd, &target_sid, &mut meta);
            imported_turns = report.imported_turns;
        }
        let page = collect_session_turns(&cwd, &target_sid, limit, before);
        (imported_turns, page)
    })
    .await;
    let (imported_turns, page) = match joined {
        Ok(value) => value,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("history read failed: {err}")})),
            )
                .into_response();
        }
    };
    // A resident child whose transcript gained turns from an external
    // pi/pi-bolt CLI is stale (its in-memory branch predates them): release
    // it so the next turn cold-resumes from the updated transcript.
    if imported_turns > 0 {
        patele_im::gateway::Gateway::release_stale_body_after_pi_sync(
            gw,
            &resolved.sid,
            imported_turns,
        )
        .await;
    }
    let payload = json!({
        "sid": sid,
        "events": page.events,
        "next_before": page.next_before,
        "has_more": page.has_more,
    });
    // Strong ETag over the exact response: the 8s SessionView poll sends it as
    // `If-None-Match` and an unchanged session history answers 304 (no body,
    // no re-render). Serialized once — the digest and the body share bytes.
    crate::routes::api_v1::snapshot_json_response("session-history", Some(0), &payload, &headers)
}

const DEFAULT_HISTORY_LIMIT: usize = 100;
const MAX_HISTORY_LIMIT: usize = 1000;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct SessionHistoryQuery {
    limit: Option<usize>,
    before: Option<String>,
}

/// PATCH body for `PATCH /api/v1/sessions/{sid}` — the only mutable field is
/// `title` (v0.8.22 P1 session-title system).
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RenameSessionRequest {
    pub title: String,
}

/// `PATCH /api/v1/sessions/{sid}`
///
/// Rename a session's user-facing title — live **or stopped** (a history row
/// in the rail is renameable exactly like a live one; `meta.json` outlives the
/// live map). The title is rule-based truncated server-side
/// (whitespace-collapsed, capped ~40 chars — never an LLM call) and recorded
/// as `TitleSource::User`, which is STICKY: it is never later overwritten by
/// the first-message auto-title or a vendor `ai-title` (see
/// [`patele_harness::apply_title`]'s precedence).
///
/// 200 `{sid, title, previous, vendor, vendor_sync:{state, detail?}}` — the
/// cleaned title actually stored plus what the VENDOR's own title surface did
/// with it (`pushed` | `deferred` | `unsupported`), so the UI can tell the
/// user honestly whether the rename crossed the vendor boundary instead of
/// implying it always does. 400 for a blank title. 404 unknown/inaccessible
/// session (project-ACL'd via `gate_sid`, same as every other
/// `/sessions/{sid}/*` route). 503 no gateway.
#[utoipa::path(
    patch,
    path = "/api/v1/sessions/{sid}",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    request_body = RenameSessionRequest,
    responses(
        (status = 200, description = "Renamed `{sid, title, previous, vendor, vendor_sync}`", body = serde_json::Value),
        (status = 400, description = "Blank title"),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_patch_session(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(body): Json<RenameSessionRequest>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    if body.title.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "title must not be blank"})),
        )
            .into_response();
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let result = {
        let guard = gw.lock().await;
        // Held across the vendor push, like `interrupt_session`'s adapter call:
        // the push is one file append / one RPC, and serializing renames keeps
        // meta.json's read-modify-write atomic against a concurrent rename.
        guard.rename_session(&sid, &body.title).await
    };
    match result {
        Ok(renamed) => {
            // A shared chat's public page shows the title too — keep it current.
            super::share::retitle_shares_for_sid(&app, &sid, &renamed.title).await;
            Json(rename_payload(&renamed)).into_response()
        }
        Err(err) if is_unknown_session_error(&err) => unknown_session(&sid),
        Err(err) => {
            tracing::warn!(%sid, %err, "rename_session failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("rename of {sid} failed: {err:#}")})),
            )
                .into_response()
        }
    }
}

/// Serialize a [`SessionRename`] for the PATCH response. Split out so the
/// wire shape — including the vendor-sync report the SPA renders — is
/// unit-testable without a live gateway.
fn rename_payload(renamed: &patele_im::gateway::SessionRename) -> serde_json::Value {
    let (state, detail) = match &renamed.vendor_sync {
        patele_harness::TitleSync::Pushed => ("pushed", None),
        patele_harness::TitleSync::Deferred(reason) => ("deferred", Some(reason.clone())),
        patele_harness::TitleSync::Unsupported => ("unsupported", None),
    };
    let mut sync = json!({ "state": state });
    if let Some(detail) = detail {
        sync["detail"] = json!(detail);
    }
    json!({
        "sid": renamed.sid,
        "title": renamed.title,
        "previous": renamed.previous,
        "vendor": renamed.vendor,
        "vendor_sync": sync,
    })
}

/// Reconstruct a session's history from its patele-owned transcript mirror
/// `<project_dir>/.patele/chat/<sid>/turns.jsonl` (the same file the W1
/// `agent_read` path reads). Each [`TurnRecord`] becomes one event
/// object; any read error folds to an empty page — a best-effort history
/// view (an absent file is the legitimate first-turn case). Split out from the
/// handler so the disk → events mapping is unit-testable without a live
/// gateway.
///
/// v0.8.8 F1 — keyed by `sid` (the transcript directory is
/// `.patele/chat/<sid>/`, not role): two same-role sessions therefore have
/// independent histories that do not bleed into each other.
#[derive(Debug, Default)]
struct SessionHistoryPage {
    events: Vec<serde_json::Value>,
    next_before: Option<String>,
    has_more: bool,
}

fn collect_session_turns(
    project_dir: &std::path::Path,
    sid: &str,
    limit: usize,
    before: Option<u64>,
) -> SessionHistoryPage {
    let path = turns_jsonl_path(project_dir, sid);
    match patele_core::journal::tail_filter_map(&path, limit, before, |line| {
        serde_json::from_slice::<TurnRecord>(line).ok()
    }) {
        Ok(tail) => SessionHistoryPage {
            events: tail.events.iter().map(turn_to_event).collect(),
            next_before: if tail.has_more {
                tail.first_offset.map(|offset| offset.to_string())
            } else {
                None
            },
            has_more: tail.has_more,
        },
        Err(_) => SessionHistoryPage::default(),
    }
}

/// Map one mirrored [`TurnRecord`] to the history event shape the SPA
/// renders. Keeps the user prompt + assistant reply + turn id/ts so a
/// reopened per-session page can seed its transcript before the live SSE
/// takes over.
fn turn_to_event(turn: &TurnRecord) -> serde_json::Value {
    let mut event = json!({
        "turn_id": turn.turn_id,
        "ts": turn.ts,
        "role": turn.role,
        "user": turn.user,
        "assistant": turn.assistant,
    });
    if !turn.attachments.is_empty() {
        event["attachments"] =
            serde_json::to_value(&turn.attachments).unwrap_or_else(|_| json!([]));
    }
    if let Some(status) = &turn.status {
        event["status"] = serde_json::to_value(status).unwrap_or(json!(null));
    }
    event
}

/// One live session's [`ThreadStatus`], awaited AFTER the caller has dropped
/// the gateway lock (resolve `(adapter, thread)` via
/// [`session_status_handle`](patele_im::gateway::Gateway::session_status_handle)
/// under the lock first — `thread_status` does fs/transport I/O and must
/// never run under the gateway mutex). A `thread_status` error degrades to
/// the empty (all-null) status, never a 5xx. This is the single source of
/// truth for a session's live statusline: shared by `GET
/// /sessions/{sid}/status` and the team graph's per-live-node model join
/// ([`super::agents::handle_agents_graph`]), so both report the same model.
/// `GET /api/v1/sessions/{sid}/status`
///
/// The session's live statusline — model + context-window usage — for the
/// SPA's per-session top bar (the web peer of the IM `/sessions` model·ctx
/// suffix). Resolves the sid → `(adapter, thread)` under the gateway lock
/// (also the 404 gate), **drops the lock**, then awaits
/// [`HarnessAdapter::thread_status`](patele_harness::HarnessAdapter::thread_status)
/// via [`resolved_thread_status`] — fs/transport I/O that must never run
/// under the gateway mutex (same lock-drop discipline as the history
/// endpoint). 200 `{sid, model, context, status_line}`; any field is `null`
/// until there is something to report (a fresh session before its first
/// turn). 404 unknown sid. 503 no gateway. A `thread_status` error degrades
/// to the empty (all-null) status, never a 5xx.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/status",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Live statusline `{sid, model, effort, context:{used_tokens, window_tokens, pct}, status_line}` (fields null until the first turn; `effort` null on models/builds with no effort axis)", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_status(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    // Resolve (adapter, thread) under the lock, then DROP the guard before the
    // async thread_status I/O.
    let resolved = {
        let guard = gw.lock().await;
        guard.session_status_handle(&sid)
    };
    let Some((adapter, thread)) = resolved else {
        return unknown_session(&sid);
    };
    let status = patele_im::gateway::resolved_thread_status(adapter, thread, &sid).await;
    let context = status.context.map(|c| {
        json!({
            // `used_tokens` / `pct` are null when no channel reports occupancy
            // — the SPA renders a dash; a zero would claim an empty context.
            "used_tokens": c.used_tokens,
            "window_tokens": c.window_tokens,
            "pct": c.pct(),
            "source": c.source,
        })
    });
    Json(json!({
        "sid": sid,
        "model": status.model,
        "effort": status.effort,
        "goal": status.goal,
        "context": context,
        "status_line": status.status_suffix(),
    }))
    .into_response()
}

/// POST body for a turn submission — `text` (required unless `attachments`
/// is non-empty). Form or JSON; `attachments` rides the JSON shape only.
#[derive(Debug, Deserialize, ToSchema)]
pub struct TurnForm {
    #[serde(default)]
    pub text: String,
    /// Composer attachments to weave into the turn text (web parity with the
    /// IM inbound attachment grammar). Empty for a plain text turn.
    #[serde(default)]
    pub attachments: Vec<TurnAttachment>,
}

/// One composer attachment named in a turn POST.
///
/// `kind: "image" | "file"` → `path` names a file previously stored by
/// `POST /projects/{slug}/uploads` (validated to live under THAT session's
/// project `.patele/uploads/` — the API accepts no arbitrary paths).
#[derive(Debug, Deserialize, ToSchema)]
pub struct TurnAttachment {
    /// `"image"` / `"file"`.
    pub kind: String,
    /// Stored upload path.
    #[serde(default)]
    pub path: Option<String>,
    /// Display name.
    #[serde(default)]
    pub name: Option<String>,
}

/// Weave validated attachments into the outgoing turn text — the web peer of
/// the IM `wrap_inbound` extra-attachment lines, emitting the SAME
/// `[attachment image_path|file_path="…"]` grammar (shared helper, so the
/// format every session is taught to `Read` never drifts). Pure aside from
/// existence checks; returns a readable error string for the 400 path.
fn build_turn_text_with_attachments(
    text: &str,
    attachments: &[TurnAttachment],
    project_dir: &std::path::Path,
) -> Result<String, String> {
    use patele_im::transport::{attachment_line, AttachmentKind, ChannelAttachment};
    let mut lines: Vec<String> = Vec::new();
    for att in attachments {
        match att.kind.as_str() {
            "image" | "file" => {
                let Some(path) = att.path.as_deref().filter(|p| !p.trim().is_empty()) else {
                    return Err(format!("attachment kind `{}` requires `path`", att.kind));
                };
                let canon = super::uploads::canonical_project_upload(
                    project_dir,
                    std::path::Path::new(path),
                )
                .map_err(|err| match err {
                    super::uploads::UploadPathError::NotFound => {
                        format!("attachment not found: {path}")
                    }
                    super::uploads::UploadPathError::OutsideUploads => {
                        format!("attachment path is outside this project's uploads dir: {path}")
                    }
                })?;
                let kind = if att.kind == "image" {
                    AttachmentKind::Image
                } else {
                    AttachmentKind::File
                };
                lines.push(attachment_line(&ChannelAttachment {
                    kind,
                    file_name: att.name.clone().unwrap_or_default(),
                    local_path: canon.to_string_lossy().into_owned(),
                    mime: None,
                    size: None,
                }));
            }
            other => return Err(format!("unknown attachment kind: {other}")),
        }
    }
    let trimmed = text.trim();
    Ok(if trimmed.is_empty() {
        lines.join("\n")
    } else {
        format!("{trimmed}\n\n{}", lines.join("\n"))
    })
}

/// `POST /api/v1/sessions/{sid}/turn`
///
/// Submits a user-text turn to the session via the spine. The turn
/// executes asynchronously — the reply + progress arrive over
/// `GET /api/v1/sessions/{sid}/events` — so success is 202
/// `{accepted:true}`. 404 only for a genuinely unknown sid (no live session
/// AND no `meta.json`); a session that was evicted for capacity, dropped by a
/// daemon restart whose rebuild failed, or explicitly stopped is COLD-RESUMED
/// on demand (resume-by-sid — the same contract IM `/use` + the sidebar resume
/// button honour) instead of 404-ing. 503 with no gateway, 400 on empty text,
/// 502 when a resumable session fails to re-spawn.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/turn",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    request_body(content = TurnForm, description = "Turn text (JSON or x-www-form-urlencoded)"),
    responses(
        (status = 202, description = "Accepted; reply/progress arrive over `/events`. `{accepted:true}`", body = serde_json::Value),
        (status = 400, description = "Empty text"),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_turn(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    headers: HeaderMap,
    Path(sid): Path<String>,
    FormOrJson(form, mode): FormOrJson<TurnForm>,
) -> Response {
    let want_en = crate::routes::request_wants_english(&headers);
    let deadline = patele_im::gateway::GatewayDeadline::start();
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    // This is the first gateway acquisition for the request. Resolve ACL and
    // liveness together under the entry-point deadline so lock queuing cannot
    // consume time invisibly before the vendor-specific timeout begins.
    let (project, is_live) = match deadline.lock(gw).await {
        Ok(guard) => (
            guard.project_slug_for_sid(&sid),
            guard.is_session_live(&sid),
        ),
        Err(err) => {
            return create_gateway_error(
                StatusCode::BAD_GATEWAY,
                format_submit_error(&err, want_en),
                &err,
                mode,
            )
        }
    };
    let Some(project) = project else {
        return unknown_session(&sid);
    };
    if !crate::routes::api_v1::can_see_project(&app, &identity, &project) {
        return unknown_session(&sid);
    }
    // Attachments make a bare send meaningful ("look at this file"), so text
    // is only required when nothing is attached.
    if form.text.trim().is_empty() && form.attachments.is_empty() {
        return create_error(
            StatusCode::BAD_REQUEST,
            "text must not be empty".into(),
            mode,
        );
    }
    let resume_slug = (!is_live).then_some(project);
    if let Some(slug) = resume_slug {
        let caller_identity = format!("web:{}", identity.web_chat_id());
        if let Err(err) = patele_im::gateway::Gateway::resume_stopped_session_shared(
            Arc::clone(gw),
            &sid,
            &caller_identity,
            Some(&slug),
            deadline,
        )
        .await
        {
            // One sid, one body: the session's body from before a daemon
            // restart is still running — not an error for a turn, which
            // queues behind it (the submit below returns the queue handle).
            let detached = matches!(
                err.downcast_ref::<patele_im::gateway::GatewayRequestError>(),
                Some(patele_im::gateway::GatewayRequestError::SessionBodyDetached { .. })
            );
            if !detached {
                tracing::warn!(%sid, %err, "auto-resume on web turn failed");
                let message = if matches!(
                    err.downcast_ref::<patele_im::gateway::GatewayRequestError>(),
                    Some(patele_im::gateway::GatewayRequestError::ExternalSessionActive { .. })
                ) {
                    err.to_string()
                } else {
                    format!("session {sid} could not be resumed: {err}")
                };
                return create_gateway_error(StatusCode::BAD_GATEWAY, message, &err, mode);
            }
        }
    }
    let text = {
        let guard = match deadline.lock(gw).await {
            Ok(guard) => guard,
            Err(err) => {
                return create_gateway_error(
                    StatusCode::BAD_GATEWAY,
                    format_submit_error(&err, want_en),
                    &err,
                    mode,
                )
            }
        };
        let Some(view) = guard
            .session_views()
            .into_iter()
            .find(|session| session.sid == sid)
        else {
            return unknown_session(&sid);
        };
        // Weave attachments into the turn text (the web peer of the IM
        // inbound attachment grammar). Project uploads live on the daemon
        // host, so a remote-host session can't see them — readable error, no
        // silent rot.
        if form.attachments.is_empty() {
            form.text
        } else {
            let Some(resolved) = guard.session_resolve(&sid) else {
                return unknown_session(&sid);
            };
            if !view.host.is_empty() && view.host != "local" {
                return create_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "session {sid} runs on remote host `{}` — attachments are not yet \
                         supported for remote sessions",
                        view.host
                    ),
                    mode,
                );
            }
            match build_turn_text_with_attachments(
                &form.text,
                &form.attachments,
                &resolved.project_dir,
            ) {
                Ok(text) => text,
                Err(msg) => return create_error(StatusCode::BAD_REQUEST, msg, mode),
            }
        }
    };
    // Web interactive path: run the gateway control-command face (/status,
    // /sessions, …) first — parity with IM — then fall back to a turn.
    let result = patele_im::gateway::Gateway::submit_web_sid_shared(
        Arc::clone(gw),
        &sid,
        text,
        &identity.web_chat_id(),
        deadline,
    )
    .await;
    match result {
        Ok(turn_id) if turn_id.starts_with("queued-behind-body:") => (
            StatusCode::ACCEPTED,
            Json(json!({
                "accepted": true,
                "queued": true,
                "queued_behind": "detached_body",
                "turn_id": turn_id,
            })),
        )
            .into_response(),
        Ok(_turn_id) => (StatusCode::ACCEPTED, Json(json!({"accepted": true}))).into_response(),
        Err(err) => {
            tracing::warn!(%sid, %err, "submit_to_sid failed");
            // pi-only: submit failures are always upstream faults. The legacy harness
            // app-server writer-lock conflict (#189) cannot occur (pi has no
            // detached thread-writer lock), so every error takes the 502 +
            // retry-advice path below.
            create_gateway_error(
                StatusCode::BAD_GATEWAY,
                format_submit_error(&err, want_en),
                &err,
                mode,
            )
        }
    }
}

/// JSON body for a one-shot delayed user turn. `send_at` and `when` are
/// aliases for the same strict daemon-local parser; exactly one is required.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateScheduledRequest {
    pub text: String,
    #[serde(default)]
    pub send_at: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
}

/// `GET /api/v1/sessions/{sid}/scheduled`.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/scheduled",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Pending and retained failed scheduled messages", body = serde_json::Value),
        (status = 404, description = "Unknown or invisible session"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_list_scheduled(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let result = gw.lock().await.scheduled_items_for_sid(&sid);
    match result {
        Ok(items) => Json(items).into_response(),
        Err(_) => unknown_session(&sid),
    }
}

/// `POST /api/v1/sessions/{sid}/scheduled` — create a one-shot delayed normal
/// user turn. Time parsing is identical to IM `/inbox` and uses daemon local
/// time while persistence/wire values are UTC RFC3339.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/scheduled",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    request_body = CreateScheduledRequest,
    responses(
        (status = 201, description = "Scheduled item", body = serde_json::Value),
        (status = 400, description = "Empty body or invalid/past/out-of-range time"),
        (status = 404, description = "Unknown or invisible session"),
        (status = 409, description = "Pending-message limit reached"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_create_scheduled(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(request): Json<CreateScheduledRequest>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "scheduled message text cannot be empty"})),
        )
            .into_response();
    }
    let when = match (request.send_at.as_deref(), request.when.as_deref()) {
        (Some(value), None) | (None, Some(value)) => value,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "provide exactly one of `send_at` or `when`"})),
            )
                .into_response()
        }
    };
    let send_at = match patele_im::scheduled::parse_send_time(when) {
        Ok(value) => value,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response()
        }
    };
    let visible_projects = if identity.is_admin {
        None
    } else {
        Some(
            patele_core::collect_projects(&app.paths)
                .unwrap_or_default()
                .into_iter()
                .filter(|project| {
                    let path = app.paths.project_dir(&project.state.slug);
                    crate::routes::api_v1::project_visible(&app, &identity, &project.state, &path)
                })
                .map(|project| project.state.slug)
                .collect::<std::collections::HashSet<_>>(),
        )
    };
    let result = gw.lock().await.create_scheduled_message(
        &sid,
        request.text,
        send_at,
        identity.owner_tag(),
        visible_projects.as_ref(),
    );
    match result {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("limit") || message.contains("already has") {
                StatusCode::CONFLICT
            } else if message.contains("unknown session") {
                StatusCode::NOT_FOUND
            } else if message.contains("cannot be empty")
                || message.contains("future")
                || message.contains("within 7 days")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%sid, error = %err, "create scheduled message failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

/// Body for `PATCH /api/v1/sessions/{sid}/scheduled/{id}` — edit a pending
/// scheduled message's text and/or fire time. At least one field is required;
/// `when` uses the same daemon-local parser as creation, `send_at` is an
/// absolute RFC3339 time.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EditScheduledRequest {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub send_at: Option<String>,
}

/// `PATCH /api/v1/sessions/{sid}/scheduled/{id}` — edit a pending scheduled
/// message (text and/or fire time). 200 with the updated row. 400 invalid
/// text/time. 404 unknown item/session. 409 the row is not pending (failed).
#[utoipa::path(
    patch,
    path = "/api/v1/sessions/{sid}/scheduled/{id}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("id" = String, Path, description = "Scheduled id (`d{n}`)"),
    ),
    request_body = EditScheduledRequest,
    responses(
        (status = 200, description = "Updated scheduled item", body = serde_json::Value),
        (status = 400, description = "Empty text or invalid/past/out-of-range time"),
        (status = 404, description = "Unknown item, session, or invisible session"),
        (status = 409, description = "Only pending scheduled messages can be edited"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_edit_scheduled(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((sid, id)): Path<(String, String)>,
    Json(request): Json<EditScheduledRequest>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.is_none() && request.when.is_none() && request.send_at.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "provide at least one of `text`, `when` or `send_at`"})),
        )
            .into_response();
    }
    if let Some(text) = request.text.as_deref() {
        if text.trim().is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "scheduled message text cannot be empty"})),
            )
                .into_response();
        }
    }
    let send_at = match (request.when.as_deref(), request.send_at.as_deref()) {
        (Some(_), Some(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "provide at most one of `when` or `send_at`"})),
            )
                .into_response()
        }
        (Some(when), None) | (None, Some(when)) => {
            match patele_im::scheduled::parse_send_time(when) {
                Ok(value) => Some(value),
                Err(err) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": err.to_string()})),
                    )
                        .into_response()
                }
            }
        }
        (None, None) => None,
    };
    let result = gw
        .lock()
        .await
        .update_scheduled_message(&sid, &id, request.text, send_at);
    match result {
        Ok(item) => Json(item).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("unknown scheduled") {
                StatusCode::NOT_FOUND
            } else if message.contains("only pending") {
                StatusCode::CONFLICT
            } else if message.contains("cannot be empty")
                || message.contains("future")
                || message.contains("within 7 days")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%sid, %id, error = %err, "edit scheduled message failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

/// `DELETE /api/v1/sessions/{sid}/scheduled/{id}` — cancel a pending row or
/// dismiss a retained failure.
#[utoipa::path(
    delete,
    path = "/api/v1/sessions/{sid}/scheduled/{id}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("id" = String, Path, description = "Scheduled id (`d{n}`)"),
    ),
    responses(
        (status = 200, description = "Cancelled/dismissed", body = serde_json::Value),
        (status = 404, description = "Unknown item, session, or invisible session"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_cancel_scheduled(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((sid, id)): Path<(String, String)>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match gw.lock().await.cancel_scheduled_message(&sid, &id) {
        Ok(_) => Json(json!({"cancelled": true, "id": id})).into_response(),
        Err(err) if err.to_string().contains("unknown scheduled") => unknown_session(&id),
        Err(err) => {
            tracing::warn!(%sid, %id, error = %err, "cancel scheduled message failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

// ── cron tasks (recurring scheduled messages) ────────────────────────────────

fn cron_task_json(task: &patele_im::cron::CronTask) -> serde_json::Value {
    let next_run_at = task
        .next_run_after(chrono::Utc::now())
        .map(|at| at.to_rfc3339());
    json!({
        "id": task.id,
        "sid": task.sid,
        "project": task.project,
        "text": task.text,
        "cron": task.cron,
        "enabled": task.enabled,
        "created_at": task.created_at.to_rfc3339(),
        "created_by": task.created_by,
        "last_run_at": task.last_run_at.map(|at| at.to_rfc3339()),
        "last_error": task.last_error,
        "next_run_at": next_run_at,
        "deferred": task.sid.is_empty(),
    })
}

/// `GET /api/v1/cron-tasks` — every cron task the caller can see across all
/// projects/sessions (the Schedule-task page's history list).
#[utoipa::path(
    get,
    path = "/api/v1/cron-tasks",
    tag = "sessions",
    responses(
        (status = 200, description = "All visible cron tasks `[{id, sid, project, title, text, cron, enabled, next_run_at, ...}]`", body = serde_json::Value),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_list_all_cron_tasks(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> Response {
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let rows: Vec<(
        patele_im::cron::CronTask,
        Option<(String, std::path::PathBuf)>,
    )> = {
        let guard = patele_im::latency::gateway_lock(gw, "web.cron.list").await;
        guard
            .cron_tasks_all()
            .into_iter()
            .filter_map(|task| {
                if task.sid.is_empty() {
                    if !crate::routes::api_v1::can_see_project(&app, &identity, &task.project) {
                        return None;
                    }
                    let dir = guard.cron_project_dir(&task.project).unwrap_or_default();
                    let project = task.project.clone();
                    return Some((task, Some((project, dir))));
                }
                let resolved = guard.session_resolve_any(&task.sid);
                match resolved {
                    Some(resolved) => {
                        if !crate::routes::api_v1::can_see_project(
                            &app,
                            &identity,
                            &resolved.project,
                        ) {
                            return None;
                        }
                        Some((task, Some((resolved.project, resolved.project_dir))))
                    }
                    None => identity.is_admin.then_some((task, None)),
                }
            })
            .collect()
    };
    let tasks: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(task, resolved)| {
            let mut value = cron_task_json(&task);
            if let Some((project, dir)) = resolved {
                value["project"] = json!(project);
                if let Ok(meta) =
                    patele_harness::execution::session_meta::read_session_meta(&dir, &task.sid)
                {
                    value["title"] = json!(meta.title);
                }
            }
            value
        })
        .collect();
    Json(json!({ "tasks": tasks })).into_response()
}

/// `GET /api/v1/sessions/{sid}/cron-tasks` — cron tasks bound to a session.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/cron-tasks",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Cron tasks `[{id, sid, project, text, cron, enabled, created_at, last_run_at, last_error, next_run_at}]`", body = serde_json::Value),
        (status = 404, description = "Unknown or invisible session"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_list_cron_tasks(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match gw.lock().await.cron_tasks_for_sid(&sid) {
        Ok(tasks) => Json(
            tasks
                .iter()
                .map(cron_task_json)
                .collect::<Vec<serde_json::Value>>(),
        )
        .into_response(),
        Err(_) => unknown_session(&sid),
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCronTaskRequest {
    pub text: String,
    pub cron: String,
}

/// `POST /api/v1/sessions/{sid}/cron-tasks` — create a recurring cron task.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/cron-tasks",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    request_body = CreateCronTaskRequest,
    responses(
        (status = 201, description = "Created cron task", body = serde_json::Value),
        (status = 400, description = "Empty text or invalid cron expression"),
        (status = 404, description = "Unknown or invisible session"),
        (status = 409, description = "Cron-task limit reached"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_create_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(request): Json<CreateCronTaskRequest>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "scheduled message text cannot be empty"})),
        )
            .into_response();
    }
    let result =
        gw.lock()
            .await
            .create_cron_task(&sid, request.text, request.cron, identity.owner_tag());
    match result {
        Ok(task) => (StatusCode::CREATED, Json(cron_task_json(&task))).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("unknown session") {
                StatusCode::NOT_FOUND
            } else if message.contains("limit") || message.contains("already has") {
                StatusCode::CONFLICT
            } else if message.contains("empty")
                || message.contains("cron")
                || message.contains("字段")
                || message.contains("宏")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%sid, error = %err, "create cron task failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateCronTaskRequest {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `PATCH /api/v1/sessions/{sid}/cron-tasks/{id}` — edit text/cron/enabled.
#[utoipa::path(
    patch,
    path = "/api/v1/sessions/{sid}/cron-tasks/{id}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("id" = String, Path, description = "Cron task id (`t{n}`)"),
    ),
    request_body = UpdateCronTaskRequest,
    responses(
        (status = 200, description = "Updated cron task", body = serde_json::Value),
        (status = 400, description = "Empty text or invalid cron expression"),
        (status = 404, description = "Unknown task, session, or invisible session"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_update_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((sid, id)): Path<(String, String)>,
    Json(request): Json<UpdateCronTaskRequest>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.is_none() && request.cron.is_none() && request.enabled.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "provide at least one of `text`, `cron` or `enabled`"})),
        )
            .into_response();
    }
    let result =
        gw.lock()
            .await
            .update_cron_task(&sid, &id, request.text, request.cron, request.enabled);
    match result {
        Ok(task) => Json(cron_task_json(&task)).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("unknown cron task") {
                StatusCode::NOT_FOUND
            } else if message.contains("empty")
                || message.contains("cron")
                || message.contains("字段")
                || message.contains("宏")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%sid, %id, error = %err, "update cron task failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

/// `DELETE /api/v1/sessions/{sid}/cron-tasks/{id}` — delete a cron task.
#[utoipa::path(
    delete,
    path = "/api/v1/sessions/{sid}/cron-tasks/{id}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("id" = String, Path, description = "Cron task id (`t{n}`)"),
    ),
    responses(
        (status = 200, description = "Deleted cron task", body = serde_json::Value),
        (status = 404, description = "Unknown task, session, or invisible session"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_delete_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((sid, id)): Path<(String, String)>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match gw.lock().await.delete_cron_task(&sid, &id) {
        Ok(task) => Json(json!({"deleted": true, "id": task.id})).into_response(),
        Err(err) if err.to_string().contains("unknown cron task") => unknown_session(&id),
        Err(err) => {
            tracing::warn!(%sid, %id, error = %err, "delete cron task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProjectCronTaskRequest {
    pub text: String,
    pub cron: String,
    /// Vendor wire token for the lazily-created session (`pi-bolt` default).
    #[serde(default)]
    pub vendor: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

fn clean_opt(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// `POST /api/v1/projects/{slug}/cron-tasks` — create a recurring task that
/// lazily creates its target session at the first due run (no empty session
/// sitting in the sidebar before then).
#[utoipa::path(
    post,
    path = "/api/v1/projects/{slug}/cron-tasks",
    tag = "sessions",
    params(("slug" = String, Path, description = "Project slug")),
    request_body = CreateProjectCronTaskRequest,
    responses(
        (status = 201, description = "Created deferred cron task", body = serde_json::Value),
        (status = 400, description = "Empty text, invalid cron, or unknown vendor"),
        (status = 404, description = "Unknown or invisible project"),
        (status = 409, description = "Cron-task limit reached"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_create_project_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(slug): Path<String>,
    Json(request): Json<CreateProjectCronTaskRequest>,
) -> Response {
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "scheduled message text cannot be empty"})),
        )
            .into_response();
    }
    let vendor = match request
        .vendor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => match parse_vendor(raw) {
            Ok(vendor) => vendor,
            Err(message) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response();
            }
        },
        None => patele_harness::default_vendor(),
    };
    let spawn = patele_im::cron::CronSpawnSpec {
        vendor: vendor.wire_name().to_string(),
        model: clean_opt(request.model),
        effort: clean_opt(request.effort),
    };
    let result = gw.lock().await.create_deferred_cron_task(
        slug.clone(),
        request.text,
        request.cron,
        identity.owner_tag(),
        spawn,
    );
    match result {
        Ok(task) => (StatusCode::CREATED, Json(cron_task_json(&task))).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("unknown project") {
                StatusCode::NOT_FOUND
            } else if message.contains("limit") || message.contains("already has") {
                StatusCode::CONFLICT
            } else if message.contains("empty")
                || message.contains("cron")
                || message.contains("字段")
                || message.contains("宏")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%slug, error = %err, "create deferred cron task failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

/// `PATCH /api/v1/projects/{slug}/cron-tasks/{id}` — edit a deferred
/// new-session cron task.
#[utoipa::path(
    patch,
    path = "/api/v1/projects/{slug}/cron-tasks/{id}",
    tag = "sessions",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("id" = String, Path, description = "Cron task id (`t{n}`)"),
    ),
    request_body = UpdateCronTaskRequest,
    responses(
        (status = 200, description = "Updated cron task", body = serde_json::Value),
        (status = 400, description = "Empty text or invalid cron expression"),
        (status = 404, description = "Unknown task or invisible project"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_update_project_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((slug, id)): Path<(String, String)>,
    Json(request): Json<UpdateCronTaskRequest>,
) -> Response {
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    if request.text.is_none() && request.cron.is_none() && request.enabled.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "provide at least one of `text`, `cron` or `enabled`"})),
        )
            .into_response();
    }
    let result = gw.lock().await.update_cron_task_for_project(
        &slug,
        &id,
        request.text,
        request.cron,
        request.enabled,
    );
    match result {
        Ok(task) => Json(cron_task_json(&task)).into_response(),
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("unknown cron task") {
                StatusCode::NOT_FOUND
            } else if message.contains("empty")
                || message.contains("cron")
                || message.contains("字段")
                || message.contains("宏")
            {
                StatusCode::BAD_REQUEST
            } else {
                tracing::warn!(%slug, %id, error = %err, "update project cron task failed");
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({"error": message}))).into_response()
        }
    }
}

/// `DELETE /api/v1/projects/{slug}/cron-tasks/{id}` — delete a deferred
/// new-session cron task.
#[utoipa::path(
    delete,
    path = "/api/v1/projects/{slug}/cron-tasks/{id}",
    tag = "sessions",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("id" = String, Path, description = "Cron task id (`t{n}`)"),
    ),
    responses(
        (status = 200, description = "Deleted cron task", body = serde_json::Value),
        (status = 404, description = "Unknown task or invisible project"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_delete_project_cron_task(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((slug, id)): Path<(String, String)>,
) -> Response {
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match gw.lock().await.delete_project_cron_task(&slug, &id) {
        Ok(task) => Json(json!({"deleted": true, "id": task.id})).into_response(),
        Err(err) if err.to_string().contains("unknown cron task") => unknown_session(&id),
        Err(err) => {
            tracing::warn!(%slug, %id, error = %err, "delete project cron task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CronPreviewRequest {
    pub cron: String,
}

/// `POST /api/v1/cron/preview` — validate a standard 5-field cron expression
/// and return its next fire times in the daemon's local timezone.
#[utoipa::path(
    post,
    path = "/api/v1/cron/preview",
    tag = "sessions",
    request_body = CronPreviewRequest,
    responses(
        (status = 200, description = "Valid cron `{valid:true, cron, normalized, next, timezone}`", body = serde_json::Value),
        (status = 400, description = "Invalid cron expression"),
    ),
)]
pub(crate) async fn handle_cron_preview(Json(request): Json<CronPreviewRequest>) -> Response {
    let expression = request.cron.trim().to_string();
    let schedule = match patele_im::cron::parse_cron(&expression) {
        Ok(schedule) => schedule,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response()
        }
    };
    let runs = patele_im::cron::upcoming(
        &expression,
        chrono::Utc::now() + chrono::Duration::seconds(1),
        3,
    );
    let next = runs
        .unwrap_or_default()
        .into_iter()
        .map(|at| at.to_rfc3339())
        .collect::<Vec<_>>();
    Json(json!({
        "valid": true,
        "cron": expression,
        "normalized": schedule.normalized,
        "next": next,
        "timezone": patele_im::scheduled::daemon_timezone_label(),
    }))
    .into_response()
}

/// Query-string fallback for `Last-Event-ID` (v0.8.22 P1, review §3.1-3).
/// `EventSource` cannot set arbitrary request headers, and
/// [`handle_session_events`] deliberately opens a BRAND NEW `EventSource` on
/// every reconnect (see `useSessionEvents.ts`'s `connect()` — it explicitly
/// closes + reopens rather than relying on the browser's own auto-retry, so
/// the browser's native "resend `Last-Event-ID` on its own reconnect"
/// behavior never applies here). The SPA therefore threads the watermark
/// through this query param; the standard header is ALSO honored (useful
/// for curl / future non-browser SSE clients, and it wins if both are
/// somehow present).
#[derive(Debug, Deserialize)]
pub(crate) struct SessionEventsQuery {
    #[serde(default)]
    pub(crate) last_event_id: Option<String>,
}

/// Resolve the reconnect watermark from the standard `Last-Event-ID` header
/// or the `?last_event_id=` query fallback. `None` for a fresh connect (no
/// watermark at all) or an unparseable value — defensive: a bad query
/// string degrades to "no replay", never a 4xx.
pub(crate) fn parse_last_event_id(headers: &HeaderMap, query: &SessionEventsQuery) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .or(query.last_event_id.as_deref())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Build the catch-up batch a (re)connecting SSE client gets BEFORE the live
/// tail: the ring's best-effort backlog replay when the caller sent a
/// `last_id` watermark.
async fn build_catchup_entries(
    app: &AppState,
    sid: &str,
    last_id: Option<u64>,
) -> Vec<(u64, GatewayEvent)> {
    match last_id {
        Some(since) => app
            .session_ring
            .replay_since(sid, since)
            .into_iter()
            .filter(|e| !is_im_only_event(&e.event))
            .map(|e| (e.seq, e.event))
            .collect(),
        None => Vec::new(),
    }
}

/// Render [`build_catchup_entries`]'s output as SSE [`Event`]s — the form
/// [`handle_session_events`] actually streams.
async fn build_catchup_events(app: &AppState, sid: &str, last_id: Option<u64>) -> Vec<Event> {
    build_catchup_entries(app, sid, last_id)
        .await
        .into_iter()
        .map(|(seq, ev)| session_event(&ev, seq))
        .collect()
}

/// `GET /api/v1/sessions/{sid}/events`
///
/// SSE stream for one session. Subscribes to the SSE replay ring's live tap
/// ([`crate::ring::SessionEventRing::subscribe`], fed by the ONE persistent
/// feeder off the gateway's event broadcast — see `crate::ring`'s module
/// doc) and keeps only entries whose `sid` matches this session id — the
/// cross-stage filter key. 15s keep-alive; a lagging consumer (broadcast
/// `Lagged`) gets a synthetic `reconnect_hint` then the stream closes for the
/// SPA's `EventSource` to auto-reconnect.
///
/// v0.8.22 P1 (review §3.1-3) — before the live tail, a (re)connecting
/// client gets a catch-up batch ([`build_catchup_events`]): the ring's
/// best-effort backlog replay when `Last-Event-ID` (header or
/// `?last_event_id=` query fallback) names a watermark. Every emitted frame
/// carries an SSE `id:` (the ring's per-sid monotonic seq) so the client can
/// dedupe a replayed frame against one it already rendered.
///
/// No-gateway: a 503 here would close the `EventSource` and the SPA would
/// retry-loop, so we instead emit a single `gateway_unavailable` SSE frame
/// and keep an (empty) keep-alive stream open — the SPA shows "no live
/// gateway" without hammering reconnects.
///
/// Unknown sid (gateway present but no session by that id) is *not* a 404
/// here: the stream simply never matches, so only keep-alives flow. A
/// session created concurrently then starts matching live — closing the
/// stream on a momentarily-unknown sid would race that.
///
/// OpenAPI note: this is a **Server-Sent Events** stream, which OpenAPI
/// cannot fully model as a JSON response body. The response is declared
/// as `text/event-stream`; each `event: progress` frame's `data` is a
/// JSON line `{id, sid, kind:"answer"|"progress", content, done?}`,
/// and the SSE frame itself carries an `id:` (the replay-ring seq).
///
/// #247 — `event: turn_state` frames (`data` = `{sid, kind:"turn_state",
/// busy, elapsed_seconds, after_seq}`, no `id:`) carry whether the session has
/// a turn in flight, whoever started it: one on connect, then one per change
/// (busy ↔ idle, or a new turn while busy) and every [`TURN_STATE_REASSERT`]
/// while busy. Derived from the daemon's in-flight-turn state each
/// [`TURN_STATE_POLL`], never replayed. `after_seq` orders the frame against
/// the replayed ones: only a frame with a higher seq can be the turn's end.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/events",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("last_event_id" = Option<String>, Query, description = "Reconnect watermark (query fallback for the `Last-Event-ID` header — EventSource can't set custom headers)"),
    ),
    responses(
        (status = 200, description = "SSE stream (text/event-stream). Frames: `event: progress` with `data` = `{id, sid, kind, content, done?}`, each carrying an SSE `id:` seq; `event: turn_state` with `data` = `{sid, kind:\"turn_state\", busy, elapsed_seconds, after_seq}` (no `id:`) — sent on connect, whenever the session's in-flight turn starts, ends or is replaced (whoever started it), and periodically while busy; only a frame with a seq above `after_seq` can end that turn. Never 503 — a no-gateway path emits one `gateway_unavailable` frame then keep-alives.", content_type = "text/event-stream"),
    ),
)]
pub(crate) async fn handle_session_events(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Query(query): Query<SessionEventsQuery>,
    headers: HeaderMap,
) -> Response {
    // v0.8.18 档1 — gate by the session's project (per-user isolation); a
    // tenant can't subscribe to a session in a project it can't see.
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let last_id = parse_last_event_id(&headers, &query);
    // Subscribe to the ring's live tap BEFORE computing the catchup batch:
    // any event recorded in the small window between the two lands in the
    // LIVE tail (a possible, harmless at-most-once duplicate the client's
    // seq-based dedup swallows) rather than a silent gap. `None` gateway
    // keeps the standalone no-gateway contract.
    let rx = app
        .gateway
        .as_ref()
        .map(|_| app.session_ring.subscribe_sid(&sid));
    let target_sid = sid.clone();
    // Unify both arms into one stream type (`Either`) so the function has a
    // single `impl Stream` return. With a gateway: the catchup batch chained
    // into the filtered live tap. Without: a one-shot `gateway_unavailable`
    // notice (then only keep-alives).
    let stream = match (rx, app.gateway.clone()) {
        (Some(rx), Some(gateway)) => {
            let catchup = build_catchup_events(&app, &sid, last_id).await;
            // #247 — the session's busy state rides the same stream, derived
            // from the daemon's in-flight turn, so a page sees a turn that
            // IM / CLI / another device started (not only its own sends).
            let probe_sid = sid.clone();
            let ring = Arc::clone(&app.session_ring);
            let turn_state = turn_state_frames(
                sid.clone(),
                move || probe_turn_state(&ring, &gateway, &probe_sid),
                TURN_STATE_POLL,
                TURN_STATE_REASSERT,
            )
            .map(|payload| Ok::<Event, Infallible>(turn_state_event(&payload)));
            // The catchup batch goes out BEFORE any turn_state frame: a
            // replayed answer of an older turn must not land after the current
            // busy snapshot, or the page would read it as the new turn's end.
            let catchup = futures::stream::iter(catchup.into_iter().map(Ok::<Event, Infallible>));
            let live = BroadcastStream::new(rx).filter_map(move |item| {
                let target_sid = target_sid.clone();
                async move {
                    match item {
                        Ok(entry) if event_matches_sid(&entry.event, &target_sid) => {
                            Some(Ok(session_event(&entry.event, entry.seq)))
                        }
                        Ok(_) => None,
                        Err(BroadcastStreamRecvError::Lagged(n)) => {
                            Some(Ok(reconnect_hint(&format!("lagged {n} events"))))
                        }
                    }
                }
            });
            catchup
                .chain(futures::stream::select(live, turn_state))
                .left_stream()
        }
        _ => futures::stream::iter(vec![Ok::<Event, Infallible>(gateway_unavailable_event())])
            .right_stream(),
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default().interval(KEEPALIVE_INTERVAL))
        .into_response()
}

/// `POST /api/v1/sessions/{sid}/interrupt`
///
/// Interrupts the session's CURRENTLY-RUNNING turn WITHOUT destroying it. The
/// session stays live + idle (its context survives), so the client can
/// immediately `/model` switch or send a follow-up. The spine's [`Gateway::interrupt_session`] reaches the adapter
/// OUT-OF-BAND (stream-json `interrupt` control_request / TUI ESC / legacy harness
/// `turn/interrupt`), so the interrupt is NOT queued behind the running turn.
/// On a `detached` sid (a process left over from before a daemon restart) it
/// ends that process and the same sid resumes with its queued turns.
/// 200 `{interrupted:true}`. 404 for an unknown sid. 503 with no gateway. Same
/// auth + project ACL (`gate_sid`) as every session-scoped route.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/interrupt",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Interrupted the running turn (session kept). `{interrupted:true}`", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_interrupt(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match patele_im::gateway::Gateway::interrupt_session_shared(gw, &sid).await {
        Ok(()) => Json(json!({"interrupted": true})).into_response(),
        Err(err) if is_unknown_session_error(&err) => unknown_session(&sid),
        Err(err) => {
            tracing::warn!(%sid, %err, "interrupt_session failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": format!("interrupt of {sid} failed: {err:#}")})),
            )
                .into_response()
        }
    }
}

/// `POST /api/v1/sessions/{sid}/model` — switch this session's model IN PLACE.
///
/// The body is `{"model": "<canonical provider/model>"}`. A resident session is
/// switched through the vendor's own `/model` directive (the adapter verifies
/// the effective model afterwards, so a rejected id fails here instead of
/// silently running the old one). Either way the pick is PERSISTED in
/// `meta.json`, so an idle release or a daemon restart resumes at it — the
/// difference between "this process runs opus" and "this session is an opus
/// session". 200 `{model, applied}`; `applied:false` = the session held no
/// process and the pick is recorded for the next resume.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/model",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Model switched and/or recorded: `{model, applied}`", body = serde_json::Value),
        (status = 400, description = "The vendor rejected the model id"),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_model(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(body): Json<ModelBody>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let deadline = patele_im::gateway::GatewayDeadline::start();
    match patele_im::gateway::Gateway::set_session_model_shared(
        gw,
        &sid,
        &body.model,
        &identity.web_chat_id(),
        deadline,
    )
    .await
    {
        Ok(switched) => {
            // The web composer's "current model" default is per identity +
            // backend: the NEXT new web session starts on what this user just
            // picked here. (IM `/model` switches do not move it.)
            if let Err(err) = patele_harness::model_catalog::record_web_default_model_in(
                &app.paths.root,
                &identity.owner_tag(),
                &switched.vendor,
                Some(&switched.model),
            ) {
                tracing::warn!(sid = %sid, %err, "could not persist web default model");
            }
            Json(json!({
                "model": switched.model,
                "applied": switched.applied,
            }))
            .into_response()
        }
        Err(err) => map_session_control_error(&sid, &err, "model switch"),
    }
}

/// Does this gateway error mean "no such session" (either wording the gateway
/// uses: `find_meta_for_sid` says "no meta.json found for session …")?
fn is_unknown_session_error(err: &anyhow::Error) -> bool {
    let text = err.to_string();
    text.starts_with("unknown session") || text.contains("no meta.json found for session")
}

/// Map a session-control gateway error onto the HTTP contract: an unknown sid
/// is 404 (it used to fall through to 400/502 because the gateway wording is
/// "no meta.json found…"), a conflict (external CLI holder / turn in flight)
/// is 409, and anything else is a 400 with the vendor's reason.
fn map_session_control_error(sid: &str, err: &anyhow::Error, what: &str) -> Response {
    if let Some(patele_im::gateway::GatewayRequestError::ExternalSessionActive {
        sid: held_sid,
        pid,
        command,
    }) = err.downcast_ref::<patele_im::gateway::GatewayRequestError>()
    {
        let mut body = json!({
            "error": format!(
                "session {held_sid} is held by an external pi/pi-bolt CLI (pid {pid}); close it or wait for it to exit"
            ),
            "error_code": "external_session_active",
        });
        if !command.is_empty() {
            body["command"] = json!(command);
        }
        return (StatusCode::CONFLICT, Json(body)).into_response();
    }
    let text = format!("{err:#}");
    if is_unknown_session_error(err) {
        return unknown_session(sid);
    }
    if text.contains("turn in flight") {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": text, "error_code": "turn_in_flight"})),
        )
            .into_response();
    }
    tracing::warn!(%sid, %err, "{what} failed");
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": format!("{what} for {sid} failed: {text}")})),
    )
        .into_response()
}

/// `POST /api/v1/sessions/{sid}/vendor` — switch an existing session's backend
/// between `pi-bolt` and `pi` (both Pi-compatible, same transcript).
///
/// A live/resident session is respawned immediately on the new backend; a
/// stopped/released session records the backend in `meta.json` for its next
/// resume. 409/400 when a turn is in flight or the backend is not installed.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/vendor",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Backend switched and/or recorded: `{vendor, applied}`", body = serde_json::Value),
        (status = 400, description = "Unknown backend or the switch was refused"),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_vendor(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(body): Json<VendorBody>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let vendor = match parse_vendor(&body.vendor) {
        Ok(vendor) => vendor,
        Err(message) => return create_error(StatusCode::BAD_REQUEST, message, InputMode::Json),
    };
    let deadline = patele_im::gateway::GatewayDeadline::start();
    match patele_im::gateway::Gateway::set_session_vendor_shared(gw.clone(), &sid, vendor, deadline)
        .await
    {
        Ok(switched) => Json(json!({
            "vendor": switched.vendor,
            "applied": switched.applied,
        }))
        .into_response(),
        Err(err) => map_session_control_error(&sid, &err, "backend switch"),
    }
}

/// Body for [`handle_session_vendor`]: `pi-bolt` or `pi`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct VendorBody {
    pub vendor: String,
}

/// Body for [`handle_session_model`]: the canonical `provider/model` id.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ModelBody {
    pub model: String,
}

/// `POST /api/v1/sessions/{sid}/effort` — switch this session's THINKING LEVEL
/// in place (pi's own ladder, `get_available_thinking_levels`).
///
/// Body `{"effort": "<level>"}`. A resident session receives the vendor's
/// `/effort <level>` directive, which the adapter applies and then verifies
/// against `get_state` — a level the current model does not support fails here
/// instead of silently keeping the old one. Either way the pick is PERSISTED
/// (`meta.effort` + the `status.json` snapshot, which a re-spawn prefers), so an
/// idle release or a restart resumes at it.
///
/// 200 `{effort, applied}`; `applied:false` = the session held no process and
/// the pick is recorded for the next resume. The vendor default is a spawn-time
/// concept with no id to send, so an empty value is a 400.
#[utoipa::path(
    post,
    path = "/api/v1/sessions/{sid}/effort",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Thinking level switched and/or recorded: `{effort, applied}`", body = serde_json::Value),
        (status = 400, description = "The vendor rejected the level"),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_effort(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
    Json(body): Json<EffortBody>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let deadline = patele_im::gateway::GatewayDeadline::start();
    match patele_im::gateway::Gateway::set_session_effort_shared(
        gw,
        &sid,
        &body.effort,
        &identity.web_chat_id(),
        deadline,
    )
    .await
    {
        Ok(switched) => Json(json!({
            "effort": switched.effort,
            "applied": switched.applied,
        }))
        .into_response(),
        Err(err) => map_session_control_error(&sid, &err, "effort switch"),
    }
}

/// Body for [`handle_session_effort`]: pi's own level token, verbatim.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EffortBody {
    pub effort: String,
}

/// `DELETE /api/v1/sessions/{sid}` — delete the session itself.
///
/// The destructive one, and what a user means by "delete this chat": the list
/// entry has to disappear with it (owner 2026-12-17). Removes the vendor
/// process (fenced out and closed; a detached body is ended too), the whole
/// `chat/<sid>/` directory — `meta.json` (the session record), `turns.jsonl`
/// (every surface's transcript), `steps.jsonl`, the Pi sidecar `pi-state.json`
/// and `status.json` — and the in-memory traces (catalog entry, principal,
/// focus routes). The project ledger (`progress.jsonl`, cost rows) is NOT
/// touched: spend that already happened stays accounted.
///
/// 200 `{deleted:true}`; 404 for an unknown (or already deleted) sid.
#[utoipa::path(
    delete,
    path = "/api/v1/sessions/{sid}",
    tag = "sessions",
    params(("sid" = String, Path, description = "Gateway session id (`s{n}`)")),
    responses(
        (status = 200, description = "Session deleted: `{deleted:true}`", body = serde_json::Value),
        (status = 404, description = "Unknown session"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_delete_session(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(sid): Path<String>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    match patele_im::gateway::Gateway::delete_session_shared(gw, &sid).await {
        Ok(()) => {
            // The chat is gone, so its public share must stop resolving too.
            super::share::remove_shares_for_sid(&app, &sid).await;
            Json(json!({"deleted": true})).into_response()
        }
        Err(err) if is_unknown_session_error(&err) => unknown_session(&sid),
        Err(err)
            if matches!(
                err.downcast_ref::<patele_im::gateway::GatewayRequestError>(),
                Some(patele_im::gateway::GatewayRequestError::ExternalSessionActive { .. })
            ) =>
        {
            gateway_json_error(StatusCode::CONFLICT, &err)
        }
        Err(err) => {
            tracing::warn!(%sid, %err, "delete_session failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": format!("delete of {sid} failed: {err:#}")})),
            )
                .into_response()
        }
    }
}

/// `GET /api/v1/sessions/{sid}/steps/{step_id}`
///
/// One finished step of the session in full — a tool call's input and
/// output, or a reasoning block's text — for the web step inspector. The live
/// activity frame names the step (`activity.step_id`) but carries only a
/// one-line summary; the detail is read on demand from the session's
/// `<project_dir>/.patele/chat/<sid>/steps.jsonl`, so megabytes of tool
/// output never ride the SSE stream. 404 for a step that has not finished
/// (or never existed). Gated like every other `/sessions/{sid}/*` route.
#[utoipa::path(
    get,
    path = "/api/v1/sessions/{sid}/steps/{step_id}",
    tag = "sessions",
    params(
        ("sid" = String, Path, description = "Gateway session id (`s{n}`)"),
        ("step_id" = String, Path, description = "The `activity.step_id` of a live activity frame")
    ),
    responses(
        (status = 200, description = "The step `{step_id, ts, kind, name, input?, output?, truncated}`", body = serde_json::Value),
        (status = 404, description = "Unknown session, or a step not (yet) recorded"),
        (status = 503, description = "No live gateway (standalone web)"),
    ),
)]
pub(crate) async fn handle_session_step(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((sid, step_id)): Path<(String, String)>,
) -> Response {
    if let Some(deny) = gate_sid(&app, &identity, &sid).await {
        return deny;
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let resolved = {
        let guard = patele_im::latency::gateway_lock(gw, "web.sessions.step").await;
        guard.session_resolve_any(&sid)
    };
    let Some(resolved) = resolved else {
        return unknown_session(&sid);
    };
    let found = tokio::task::spawn_blocking(move || {
        patele_harness::execution::turns_mirror::find_step(
            &resolved.project_dir,
            &resolved.sid,
            &step_id,
        )
    })
    .await;
    match found {
        Ok(Ok(Some(record))) => Json(record).into_response(),
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "step not recorded (still running, or unknown)"})),
        )
            .into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("reading steps of {sid} failed: {err:#}")})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("step lookup panicked: {err}")})),
        )
            .into_response(),
    }
}

// ── v0.8.21 history / resume / external-import ───────────────────────────────

/// `GET /api/v1/projects/{slug}/sessions/history`
///
/// Lists *stopped* patele sessions for this project — sessions with a
/// `meta.json` on disk that are NOT currently in the gateway live map.
/// Caller-lazy: only invoked when the user expands "more history" in the UI.
/// 200 `[HistorySessionView]` sorted by `last_active` desc.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/sessions/history",
    tag = "sessions",
    params(("slug" = String, Path, description = "Project slug")),
    responses(
        (status = 200, description = "Stopped sessions list", body = serde_json::Value),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_session_history_list(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path(slug): Path<String>,
) -> Response {
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    // Parse Pi transcripts OUTSIDE the gateway mutex; the subsequent
    // list_history_sessions then hits the in-memory (len, mtime) cache.
    prewarm_pi_sessions(app.paths.project_dir(&slug)).await;
    Json(history_session_views(gw, &slug).await).into_response()
}

/// Warm the Pi-transcript parse cache for one project outside the gateway
/// lock (cold first loads parse tens of MB of JSONL).
async fn prewarm_pi_sessions(project_dir: std::path::PathBuf) {
    let _ = tokio::task::spawn_blocking(move || {
        patele_harness::execution::pi_sessions::warm_pi_session_caches(&project_dir);
    })
    .await;
}

/// One project's stopped-session history rows (shared by `GET
/// .../sessions/history` and `GET /api/v1/rail`).
pub(crate) async fn history_session_views(
    gw: &Arc<tokio::sync::Mutex<patele_im::gateway::Gateway>>,
    slug: &str,
) -> Vec<serde_json::Value> {
    let metas = {
        let mut guard = patele_im::latency::gateway_lock(gw, "web.sessions.history_list").await;
        guard.list_history_sessions(slug)
    };
    metas
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "sid": m.sid,
                "slug": m.slug,
                "vendor": format!("{:?}", m.vendor).to_lowercase(),
                "protocol": format!("{:?}", m.protocol).to_lowercase().replace("json", "-json"),
                "role": m.role,
                "permission_mode": format!("{:?}", m.permission_mode).to_lowercase(),
                "owner": m.owner,
                "vendor_uuid": m.vendor_uuid,
                "created_at": m.created_at,
                "last_active": m.last_active,
                "origin": format!("{:?}", m.origin).to_lowercase(),
                "transcript_present": !m.vendor_uuid.is_empty(),
                // v0.8.22 P1 — session-title system: surface the title (if
                // any) + the casually-added turn_count/cost_usd bookkeeping.
                "title": m.title,
                "turn_count": m.turn_count,
                "cost_usd": m.cost_usd,
            })
        })
        .collect()
}

/// `GET /api/v1/rail` — EVERY visible project's live sessions + stopped
/// history in ONE response, the sidebar rail's polling endpoint. Replaces the
/// per-project `GET .../sessions` + `GET .../sessions/history` fan-out (2
/// requests per project per tick) with one request carrying an ETag: an
/// unchanged rail answers `304 Not Modified` with no body.
#[utoipa::path(
    get,
    path = "/api/v1/rail",
    tag = "sessions",
    responses(
        (status = 200, description = "All visible projects' rail `{projects: {slug: {live, history}}}`", body = serde_json::Value),
        (status = 304, description = "Not modified (If-None-Match matched)"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_rail(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    headers: HeaderMap,
) -> Response {
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let summaries = patele_core::collect_projects(&app.paths).unwrap_or_default();
    let workspace_user = crate::routes::api_v1::workspace_username_for_identity(&app, &identity);
    let mut visible: Vec<(String, std::path::PathBuf)> = summaries
        .into_iter()
        .filter_map(|summary| {
            let project_dir = app.paths.project_dir(&summary.state.slug);
            let visible = crate::routes::api_v1::project_visible_to_identity(
                &app,
                &identity,
                workspace_user.as_deref(),
                &summary.state,
                &project_dir,
            );
            visible.then_some((summary.state.slug, project_dir))
        })
        .collect();
    visible.sort_by(|a, b| a.0.cmp(&b.0));
    // Pi transcript caches are warmed once at server start
    // (`spawn_pi_session_prewarm`), so the periodic rail poll does not repeat
    // that scan on every request.
    let slugs: Vec<String> = visible.into_iter().map(|(slug, _)| slug).collect();
    let visible_slugs: HashSet<String> = slugs.iter().cloned().collect();
    let mut projects = serde_json::Map::new();
    for slug in slugs {
        let live = live_session_views(&app, gw, &slug).await;
        let history = history_session_views(gw, &slug).await;
        projects.insert(slug, json!({"live": live, "history": history}));
    }
    // Session ids that carry cron tasks (the sidebar paints a clock before
    // their title) + session ids with any FUTURE scheduled occurrence (the
    // sidebar 「定时任务」 badge count). Same visibility rule as the listings.
    let (cron_sids, scheduled_sids) = {
        let guard = patele_im::latency::gateway_lock(gw, "web.cron.sids").await;
        let mut visible_cron = Vec::new();
        let mut visible_scheduled = Vec::new();
        // Reuse the already-computed visible project set: `can_see_project`
        // reloads project state + tenant registry from disk, so asking it per
        // task/sid made every rail poll repeat that I/O.
        let project_allowed = |project: &str| {
            visible_slugs.contains(project)
                || crate::routes::api_v1::can_see_project(&app, &identity, project)
        };
        for sid in guard.cron_sids() {
            match guard.session_resolve_any(&sid) {
                Some(resolved) => {
                    if project_allowed(&resolved.project) {
                        visible_cron.push(sid);
                    }
                }
                None => {
                    if identity.is_admin {
                        visible_cron.push(sid);
                    }
                }
            }
        }
        for sid in guard.scheduled_active_sids() {
            match guard.session_resolve_any(&sid) {
                Some(resolved) => {
                    if project_allowed(&resolved.project) {
                        visible_scheduled.push(sid);
                    }
                }
                None => {
                    if identity.is_admin {
                        visible_scheduled.push(sid);
                    }
                }
            }
        }
        // Deferred new-session tasks count as one future session each.
        for task in guard.cron_tasks_all() {
            if task.sid.is_empty() && task.enabled && project_allowed(&task.project) {
                visible_scheduled.push(format!("deferred:{}:{}", task.project, task.id));
            }
        }
        (visible_cron, visible_scheduled)
    };
    let payload = json!({
        "projects": serde_json::Value::Object(projects),
        "cron_sids": cron_sids,
        "scheduled_sids": scheduled_sids,
    });
    crate::routes::api_v1::snapshot_json_response("rail", Some(0), &payload, &headers)
}

/// `POST /api/v1/projects/{slug}/sessions/{sid}/resume`
///
/// Re-activate a stopped patele session: read its `meta.json`, re-insert
/// into the gateway live map, spawn the child. 200 `{sid}` on success.
#[utoipa::path(
    post,
    path = "/api/v1/projects/{slug}/sessions/{sid}/resume",
    tag = "sessions",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("sid"  = String, Path, description = "Session id"),
    ),
    responses(
        (status = 200, description = "Resumed `{sid}`", body = serde_json::Value),
        (status = 404, description = "Session or project not found"),
        (status = 503, description = "No live gateway"),
    ),
)]
pub(crate) async fn handle_session_resume(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    Path((slug, sid)): Path<(String, String)>,
) -> Response {
    let deadline = patele_im::gateway::GatewayDeadline::start();
    if !crate::routes::api_v1::can_see_project(&app, &identity, &slug) {
        return project_not_visible(&slug);
    }
    let Some(gw) = app.gateway.as_ref() else {
        return no_gateway();
    };
    let caller_identity = format!("web:{}", identity.web_chat_id());
    let result = patele_im::gateway::Gateway::resume_stopped_session_shared(
        Arc::clone(gw),
        &sid,
        &caller_identity,
        Some(&slug),
        deadline,
    )
    .await;
    match result {
        Ok(resumed_sid) => Json(json!({"sid": resumed_sid})).into_response(),
        Err(err) => {
            tracing::warn!(%sid, %err, "resume_stopped_session failed");
            gateway_json_error(StatusCode::NOT_FOUND, &err)
        }
    }
}

/// The per-session SSE filter key (cross-stage from the spine): keep a
/// [`GatewayEvent`] iff its `sid` is exactly `Some(target)`. Events with a
/// different `sid` — or none at all (for example the D6 `interaction/ask`
/// hook prompt or an IM-only file send) — are dropped. Web-bound outbound
/// files carry their server-resolved caller sid.
fn event_matches_sid(ev: &GatewayEvent, target: &str) -> bool {
    ev.sid.as_deref() == Some(target)
}

/// True for [`GatewayEvent`]s the web SSE must never emit because they have no
/// web representation (v0.8.19): the 👀 ack `Reaction` is an IM-only affordance
/// (Telegram message reaction). The web chat has its own UI, so these are
/// dropped at the stream filter, keeping the SSE contract unchanged. Delegates
/// to [`crate::ring::is_im_only_event`] — v0.8.22 P1 moved the canonical
/// definition there so the ring feeder can skip recording them at all (they
/// never occupy a ring slot / never reach the live tap), while this local
/// name stays stable for every existing call site + test in this module.
fn is_im_only_event(ev: &GatewayEvent) -> bool {
    crate::ring::is_im_only_event(ev)
}

/// Build the `event: progress` SSE frame for one [`GatewayEvent`]. The
/// payload is a single-line JSON object carrying the event `id`, its `sid`,
/// a `kind` label (`"answer"` / `"progress"`, with `done` for a finalizing
/// progress update), and the user-visible `content`. Choice prompts arrive
/// as `Answer` events whose `options` are non-empty; those are surfaced too
/// so the SPA can render them. The SSE event name stays `progress` so the
/// SPA's existing per-session parser handles it unchanged.
///
/// v0.8.22 P1 (review §3.1-3) — also sets the SSE-protocol `id:` field to
/// `seq` (the replay ring's per-sid monotonic sequence number), which is
/// what a client's `Last-Event-ID` reconnect watermark is built from and
/// what its dedup logic compares against a replayed/reseeded frame's
/// `MessageEvent.lastEventId`.
fn session_event(ev: &GatewayEvent, seq: u64) -> Event {
    let builder = Event::default()
        .event("progress")
        .data(session_event_payload(ev).to_string());
    // Transient frames (seq 0: streaming text deltas) carry NO SSE `id:` so
    // they never advance the client's Last-Event-ID replay watermark.
    if seq > 0 {
        builder.id(seq.to_string())
    } else {
        builder
    }
}

/// The JSON payload [`session_event`] serializes (split out for unit tests —
/// asserting on an `axum` `Event`'s rendered body is awkward).
///
/// v0.9.0 W4 (F4) — also carries `slug` (unconditionally, `null` when
/// unknown) and, for a [`GatewayEventKind::Delegation`], the
/// `relation`/`parent_sid`/`child_sid`/`title?`/`reason?` fields — so
/// `GET /api/v1/agents/events` (`crate::routes::agents`) can reuse this exact
/// serializer for the team view's global SSE frames instead of duplicating
/// the shape. `pub(crate)` for that cross-module reuse.
///
/// WEB-TS-1 — also carries `ts`: a server-side timestamp serialized through
/// chrono's [`chrono::DateTime`] serde, the exact RFC 3339 shape the mirrored
/// `TurnRecord.ts` writes into turns.jsonl, so live frames and history events
/// share one clock/format and the SPA never needs its own `Date.now()`.
/// Additive: old clients ignore the field.
pub(crate) fn session_event_payload(ev: &GatewayEvent) -> serde_json::Value {
    use patele_im::gateway::GatewayEventKind;
    let (kind, done) = match &ev.kind {
        GatewayEventKind::Answer => ("answer", false),
        GatewayEventKind::Progress { done, .. } => ("progress", *done),
        // Streaming assistant-text delta (web-only, transient).
        GatewayEventKind::Delta => ("delta", false),
        // v0.8.19 — structured per-step activity (web-only; IM drops it).
        GatewayEventKind::Activity { .. } => ("activity", false),
        // v0.8.19 — the 👀 ack `Reaction` is IM-only and is filtered out by
        // `is_im_only_event` before this serializer ever runs; the arm exists
        // only to keep the match exhaustive (a no-op label, never emitted).
        GatewayEventKind::Reaction { .. } => ("reaction", false),
        // v0.9.0 W4 — a delegation lifecycle transition (team view only; a
        // per-sid stream never sees one since `sid` is always `None` on a
        // `Delegation` event, so `event_matches_sid` filters it out upstream
        // of this call — the arm exists for the global agents SSE + match
        // exhaustiveness).
        GatewayEventKind::Delegation { .. } => ("delegation", false),
        GatewayEventKind::SessionLifecycle { .. } => ("session_lifecycle", false),
        GatewayEventKind::ScheduledChanged => ("scheduled_changed", false),
    };
    let mut payload = json!({
        "id": ev.id,
        "sid": ev.sid,
        "slug": ev.slug,
        "kind": kind,
        "content": ev.content,
        // WEB-TS-1 — server-side frame timestamp; serialized via chrono's
        // `DateTime<Utc>` serde → the same RFC 3339 shape as turns.jsonl `ts`.
        "ts": chrono::Utc::now(),
    });
    if done {
        payload["done"] = serde_json::Value::Bool(true);
    }
    // #209 — said only when true: an answer the turn delivered on its way,
    // with the turn still running. Every other answer ends the exchange.
    if ev.interim {
        payload["interim"] = serde_json::Value::Bool(true);
    }
    if let Some(status) = &ev.status {
        payload["status"] = serde_json::to_value(status).unwrap_or(json!(null));
    }
    let attachments = ev
        .attachments
        .iter()
        .filter(|file| !file.id.is_empty())
        .filter_map(|file| file.attachment_ref().ok())
        .collect::<Vec<_>>();
    if !attachments.is_empty() {
        payload["attachments"] = serde_json::to_value(attachments).unwrap_or_else(|_| json!([]));
    }
    // v0.8.19 — attach the structured activity form so the web chat can render
    // it as an activity card (the shared `progress::activity_for` summary +
    // kind + item_id for start↔complete dedup). IM never sees this branch.
    if let GatewayEventKind::Activity { activity, .. } = &ev.kind {
        payload["activity"] = serde_json::to_value(activity).unwrap_or(serde_json::Value::Null);
    }
    // v0.9.0 W4 — the team view's edge/status reducer input.
    if let GatewayEventKind::Delegation {
        relation,
        parent_sid,
        child_sid,
        title,
        reason,
    } = &ev.kind
    {
        payload["relation"] = json!(relation);
        payload["parent_sid"] = json!(parent_sid);
        payload["child_sid"] = json!(child_sid);
        if let Some(title) = title {
            payload["title"] = json!(title);
        }
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
    }
    if let GatewayEventKind::SessionLifecycle { state, reason } = &ev.kind {
        payload["state"] = json!(state);
        payload["reason"] = json!(reason);
    }
    payload
}

/// Synthetic lag/close frame — mirrors [`super::sse`]'s `reconnect_hint`.
/// `pub(crate)` — also reused by `crate::routes::agents`'s global SSE.
pub(crate) fn reconnect_hint(reason: &str) -> Event {
    Event::default()
        .event("reconnect_hint")
        .data(json!({ "type": "reconnect_hint", "reason": reason }).to_string())
}

/// One-shot notice emitted on the no-gateway SSE path. `pub(crate)` — also
/// reused by `crate::routes::agents`'s global SSE.
pub(crate) fn gateway_unavailable_event() -> Event {
    Event::default()
        .event("gateway_unavailable")
        .data(json!({ "type": "gateway_unavailable", "reason": "no live gateway" }).to_string())
}

/// How often an open session stream re-reads the daemon's in-flight turn
/// (#247). One read is a ring lookup plus a `try_lock` and a map lookup.
pub(crate) const TURN_STATE_POLL: Duration = Duration::from_secs(1);

/// While a turn stays in flight, how often its `turn_state` is sent again even
/// though nothing changed (#247): the backstop that heals a page which ended
/// the turn on a frame it could not order. The one known window: the ring
/// feeder stamps seqs asynchronously, so when turn A's final answer is still
/// in the feeder as back-to-back turn B is read busy, A's answer takes a seq
/// above B's `after_seq` and ends B on the page — until this re-send.
pub(crate) const TURN_STATE_REASSERT: Duration = Duration::from_secs(2);

/// One read of a session's turn state (#247).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TurnStateRead {
    /// The newest replay-ring seq for the sid, read BEFORE the turn: every
    /// frame with a seq up to it was recorded before this state, so none of
    /// them can be this turn's end — whatever order they reach the page in.
    pub(crate) after_seq: u64,
    /// The in-flight turn, if any.
    pub(crate) live: Option<patele_core::stall::LiveTurn>,
}

/// #247 — read `sid`'s turn state from the daemon's ONE in-flight-turn truth
/// ([`Gateway::live_turn_for`](patele_im::gateway::Gateway::live_turn_for):
/// `turn_started_at`, which every turn entry — web, IM, CLI, MCP delegation —
/// goes through, and which IM `/status`, MCP `agent_read` and the session
/// list's `working` already read). `None` = the gateway lock is held right
/// now: skip this read rather than queue on a hot lock.
fn probe_turn_state(
    ring: &crate::ring::SessionEventRing,
    gateway: &tokio::sync::Mutex<patele_im::gateway::Gateway>,
    sid: &str,
) -> Option<TurnStateRead> {
    let after_seq = ring.last_seq(sid);
    let guard = gateway.try_lock().ok()?;
    Some(TurnStateRead {
        after_seq,
        live: guard.live_turn_for(sid),
    })
}

/// The `turn_state` frame body: is a turn in flight, for how long, and which
/// replay-ring seq it was read after.
pub(crate) fn turn_state_payload(sid: &str, read: TurnStateRead) -> serde_json::Value {
    json!({
        "sid": sid,
        "kind": "turn_state",
        "busy": read.live.is_some(),
        "elapsed_seconds": read.live.map(|turn| turn.elapsed_seconds),
        "after_seq": read.after_seq,
    })
}

/// #247 — the session stream's busy signal, DERIVED from the daemon's
/// in-flight-turn truth rather than emitted at each place a turn starts or
/// ends, so a new turn entry point is covered without touching it. Yields the
/// current state at once, then a frame when it changes — busy ↔ idle, or a
/// DIFFERENT turn while busy ([`LiveTurn::started_at`](patele_core::stall::LiveTurn::started_at)
/// is the turn's identity: a turn that ended and the next one that started
/// between two reads would otherwise look like one unbroken turn) — and,
/// while busy, again every `reassert` (see [`TURN_STATE_REASSERT`]). A read
/// the probe skips (`None`, lock busy) changes nothing.
pub(crate) fn turn_state_frames<P>(
    sid: String,
    probe: P,
    every: Duration,
    reassert: Duration,
) -> impl futures::Stream<Item = serde_json::Value> + Send + 'static
where
    P: FnMut() -> Option<TurnStateRead> + Send + 'static,
{
    // State: (probe, the turn last reported — `Some(None)` = idle —, when it
    // was last sent, and whether to wait before the next read).
    futures::stream::unfold(
        (
            probe,
            None::<Option<std::time::Instant>>,
            None::<tokio::time::Instant>,
            false,
        ),
        move |(mut probe, mut last, mut sent, mut wait)| {
            let sid = sid.clone();
            async move {
                loop {
                    if wait {
                        tokio::time::sleep(every).await;
                    }
                    wait = true;
                    let Some(read) = probe() else { continue };
                    let turn = read.live.map(|turn| turn.started_at);
                    let due = turn.is_some() && sent.is_some_and(|at| at.elapsed() >= reassert);
                    if last != Some(turn) || due {
                        last = Some(turn);
                        sent = Some(tokio::time::Instant::now());
                        return Some((turn_state_payload(&sid, read), (probe, last, sent, wait)));
                    }
                }
            }
        },
    )
}

fn turn_state_event(payload: &serde_json::Value) -> Event {
    // No `id:` — a derived state, not a ring event: it must not move the
    // client's `Last-Event-ID` replay watermark.
    Event::default()
        .event("turn_state")
        .data(payload.to_string())
}

/// Shared POST error responder honoring the [`FormOrJson`] mode
/// convention: form ⇒ plain text, JSON ⇒ `{ "ok": false, "error": ... }`.
fn create_error(status: StatusCode, msg: String, mode: InputMode) -> Response {
    match mode {
        InputMode::Form => (status, msg).into_response(),
        InputMode::Json => (status, Json(json!({"ok": false, "error": msg}))).into_response(),
    }
}

fn create_gateway_error(
    status: StatusCode,
    msg: String,
    err: &anyhow::Error,
    mode: InputMode,
) -> Response {
    let kind = err.downcast_ref::<patele_im::gateway::GatewayRequestError>();
    let code = kind.map(patele_im::gateway::GatewayRequestError::error_code);
    // An external pi/pi-bolt CLI holding the session is a state conflict,
    // not an upstream failure: the request is valid, it just cannot be
    // driven from here while that process owns the transcript.
    let status = match kind {
        Some(patele_im::gateway::GatewayRequestError::ExternalSessionActive { .. }) => {
            StatusCode::CONFLICT
        }
        _ => status,
    };
    match (mode, code) {
        (InputMode::Json, Some(error_code)) => (
            status,
            Json(json!({"ok": false, "error": msg, "error_code": error_code})),
        )
            .into_response(),
        _ => create_error(status, msg, mode),
    }
}

fn gateway_json_error(default_status: StatusCode, err: &anyhow::Error) -> Response {
    match err.downcast_ref::<patele_im::gateway::GatewayRequestError>() {
        // A detached body is a state conflict, not an upstream failure: the
        // session exists and is alive, it just cannot be driven yet.
        Some(
            kind @ (patele_im::gateway::GatewayRequestError::SessionBodyDetached { .. }
            | patele_im::gateway::GatewayRequestError::ExternalSessionActive { .. }),
        ) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": err.to_string(),
                "error_code": kind.error_code()
            })),
        )
            .into_response(),
        Some(kind) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": err.to_string(),
                "error_code": kind.error_code()
            })),
        )
            .into_response(),
        None => (default_status, Json(json!({"error": err.to_string()}))).into_response(),
    }
}

fn format_create_session_error(err: &anyhow::Error, want_en: bool) -> String {
    let raw = err.to_string();
    if let Some(project) = raw.strip_prefix("unknown project: ") {
        return if want_en {
            format!(
                "Project not found: {project}. Next: run `patele init` in the project directory, or pick an existing project."
            )
        } else {
            format!(
                "项目不存在: {project}。下一步: 先在项目目录运行 patele init，或从已有项目列表重新选择。"
            )
        };
    }
    if let Some(rest) = raw.strip_prefix("spawn failed: ") {
        return if want_en {
            format!(
                "Session failed to start: {rest}. Next: check the project and role, then retry or restart `patele start`."
            )
        } else {
            format!("会话启动失败: {rest}。下一步: 请检查项目和角色后重试，或重启 patele start。")
        };
    }
    if want_en {
        format!(
            "Session failed to start: {raw}. Next: check the project and role, then retry or restart `patele start`."
        )
    } else {
        format!("会话启动失败: {raw}。下一步: 请检查项目和角色后重试，或重启 patele start。")
    }
}

fn format_submit_error(err: &anyhow::Error, want_en: bool) -> String {
    if matches!(
        err.downcast_ref::<patele_im::gateway::GatewayRequestError>(),
        Some(patele_im::gateway::GatewayRequestError::ExternalSessionActive { .. })
    ) {
        return err.to_string();
    }
    let raw = err.to_string();
    let detail = raw.strip_prefix("submit failed: ").unwrap_or(&raw);
    // pi-only: every submit error gets the generic retry advice.
    if want_en {
        format!(
            "Send failed: {detail}. Next: retry; if it still fails, refresh the session list or start a new chat."
        )
    } else {
        format!("发送失败: {detail}。下一步: 请重试；如果仍失败，刷新会话列表或重新 /new。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #247 — a scripted probe for [`turn_state_frames`]: each read takes the
    /// next scripted answer — `None` = lock held, `Some(None)` = idle,
    /// `Some(Some((turn, elapsed)))` = turn number `turn` in flight for
    /// `elapsed` seconds. Once the script runs out the lock reads as held
    /// forever (no further frames).
    fn scripted_probe(
        script: Vec<Option<Option<(u64, u64)>>>,
    ) -> impl FnMut() -> Option<TurnStateRead> + Send + 'static {
        let base = std::time::Instant::now();
        let mut script = std::collections::VecDeque::from(script);
        let mut reads = 0;
        move || {
            reads += 1;
            script.pop_front().flatten().map(|turn| TurnStateRead {
                // Stand-in for the ring: a later read sees a later seq.
                after_seq: reads,
                live: turn.map(|(turn, elapsed)| patele_core::stall::LiveTurn {
                    silent_seconds: 0,
                    elapsed_seconds: elapsed,
                    stuck_after_seconds: 300,
                    started_at: base + Duration::from_secs(turn),
                }),
            })
        }
    }

    /// Effectively never re-assert (the change-only behaviour under test).
    const NO_REASSERT: Duration = Duration::from_secs(3600);

    /// Drain `frames` until it goes quiet, as `(busy, elapsed_seconds)`.
    async fn drain_turn_states(
        frames: impl futures::Stream<Item = serde_json::Value>,
    ) -> Vec<(bool, Option<u64>)> {
        let mut frames = Box::pin(frames);
        let mut seen = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(200), frames.next()).await
        {
            assert_eq!(frame["kind"], "turn_state");
            assert_eq!(frame["sid"], "s9");
            seen.push((
                frame["busy"].as_bool().unwrap(),
                frame["elapsed_seconds"].as_u64(),
            ));
        }
        seen
    }

    /// #247 — the current state goes out at once, then only changes: an idle
    /// read after an idle frame and a busy read during the same turn are
    /// silent; a turn starting or ending is a frame.
    #[tokio::test]
    async fn turn_state_frames_send_the_current_state_then_only_changes() {
        let probe = scripted_probe(vec![
            Some(None),
            Some(None),
            Some(Some((1, 3))),
            Some(Some((1, 4))),
            Some(Some((1, 5))),
            Some(None),
            Some(None),
        ]);
        let frames = turn_state_frames("s9".into(), probe, Duration::from_millis(1), NO_REASSERT);
        assert_eq!(
            drain_turn_states(frames).await,
            vec![(false, None), (true, Some(3)), (false, None)]
        );
    }

    /// #247 — one turn ending and the next starting between two reads still
    /// reaches the page as a second start — even when both read as 0s
    /// elapsed: the turn's identity changed, not (necessarily) its clock.
    #[tokio::test]
    async fn turn_state_frames_resend_busy_for_a_new_turn_between_reads() {
        let probe = scripted_probe(vec![
            Some(Some((1, 0))),
            Some(Some((2, 0))),
            Some(Some((2, 1))),
            Some(Some((3, 7))),
        ]);
        let frames = turn_state_frames("s9".into(), probe, Duration::from_millis(1), NO_REASSERT);
        assert_eq!(
            drain_turn_states(frames).await,
            vec![(true, Some(0)), (true, Some(0)), (true, Some(7))]
        );
    }

    /// #247 — a busy turn is re-sent every `reassert` even though nothing
    /// changed, each with the newer ring seq it was read after: the backstop
    /// for a page that wrongly ended it. Idle is never re-sent.
    #[tokio::test]
    async fn turn_state_frames_reassert_a_running_turn_with_a_fresh_seq() {
        let probe = scripted_probe(vec![
            Some(Some((1, 0))),
            Some(Some((1, 1))),
            Some(None),
            Some(None),
        ]);
        let frames =
            turn_state_frames("s9".into(), probe, Duration::from_millis(1), Duration::ZERO);
        let mut frames = Box::pin(frames);
        let mut seen = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(200), frames.next()).await
        {
            seen.push((
                frame["busy"].as_bool().unwrap(),
                frame["after_seq"].as_u64().unwrap(),
            ));
        }
        assert_eq!(seen, vec![(true, 1), (true, 2), (false, 3)]);
    }

    /// #247 — a read that finds the gateway lock held is skipped, not taken
    /// for "idle": it neither emits nor resets what the next read compares to.
    #[tokio::test]
    async fn turn_state_frames_skip_reads_while_the_gateway_lock_is_held() {
        let probe = scripted_probe(vec![
            None,
            None,
            Some(Some((1, 5))),
            None,
            Some(Some((1, 6))),
            None,
            Some(None),
        ]);
        let frames = turn_state_frames("s9".into(), probe, Duration::from_millis(1), NO_REASSERT);
        assert_eq!(
            drain_turn_states(frames).await,
            vec![(true, Some(5)), (false, None)]
        );
    }

    /// pi-only contract: every submit error gets the generic retry advice.
    /// The legacy harness app-server writer-lock special case is gone (pi has no
    /// detached thread-writer lock), so `format_submit_error` never suppresses
    /// the retry hint. This replaces the old #189 writer-lock test.
    #[test]
    fn format_submit_error_always_advises_retry_for_pi() {
        // Even an error shaped like the old legacy harness writer-lock rejection now
        // gets the retry advice, because pi cannot produce that conflict.
        let held = anyhow::anyhow!(
            "submit failed: thread/resume (ensure-loaded): jsonrpc error -32600: thread 01a0 already has an active writer"
        );
        assert!(format_submit_error(&held, false).contains("请重试"));
        let other = anyhow::anyhow!("submit failed: thread not found");
        assert!(format_submit_error(&other, false).contains("请重试"));
        assert!(format_submit_error(&other, true).contains("Send failed"));
    }

    #[test]
    fn parse_vendor_accepts_pi_case_insensitively() {
        assert_eq!(parse_vendor("pi").unwrap(), AgentVendor::Pi);
        assert_eq!(parse_vendor("  PI ").unwrap(), AgentVendor::Pi);
    }

    #[test]
    fn parse_vendor_rejects_unknown() {
        for bad in ["future", "other", "gemini", "", "pi-cli"] {
            assert!(parse_vendor(bad).is_err(), "{bad:?} must be rejected");
        }
        // The error must name the accepted set so a client can self-correct.
        let err = parse_vendor("future").unwrap_err();
        assert!(err.contains("expected pi"), "{err}");
    }

    #[test]
    fn collect_session_turns_reads_mirrored_turns() {
        // v0.8.8 F1 — the history handler reads the patele-owned mirror
        // `<project_dir>/.patele/chat/<sid>/turns.jsonl` (resolved from the
        // gateway sid), NOT the flat progress.jsonl and NOT a role-keyed dir.
        // Seed two turns and one garbage line; expect two well-formed history
        // events in order.
        use patele_harness::execution::turns_mirror::append_turn;
        let tmp = tempfile::TempDir::new().unwrap();
        let project_dir = tmp.path();
        // Key the mirror by the session sid (the trailing `s<N>`), not the role.
        let sid = "s1";
        let mk = |id: &str, user: &str, assistant: &str| TurnRecord {
            exec_turn_id: None,
            turn_id: id.into(),
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: "reviewer".into(),
            user: user.into(),
            assistant: assistant.into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        };
        append_turn(project_dir, sid, &mk("t1", "review the diff", "LGTM")).unwrap();
        append_turn(project_dir, sid, &mk("t2", "and the tests?", "all green")).unwrap();
        // A half-flushed / garbage line must be skipped (read_all_turns drops it).
        let path = patele_harness::execution::turns_mirror::turns_jsonl_path(project_dir, sid);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "not-json").unwrap();
        }
        let events = collect_session_turns(project_dir, sid, 100, None).events;
        assert_eq!(events.len(), 2, "two parseable turns → two events");
        assert_eq!(events[0]["turn_id"], "t1");
        assert_eq!(events[0]["user"], "review the diff");
        assert_eq!(events[0]["assistant"], "LGTM");
        assert_eq!(events[1]["turn_id"], "t2");
        assert_eq!(events[1]["assistant"], "all green");
    }

    #[test]
    fn collect_session_turns_two_same_role_sids_do_not_bleed() {
        // v0.8.8 F1 (acceptance d) — the BUG-3 root: two sessions of the SAME
        // role keep INDEPENDENT histories because the mirror is keyed by sid,
        // not role. Write a turn under sid1 + a turn under sid2; collecting by
        // sid1 must see ONLY sid1's turn (no cross-bleed).
        use patele_harness::execution::turns_mirror::append_turn;
        let tmp = tempfile::TempDir::new().unwrap();
        let project_dir = tmp.path();
        let mk = |id: &str, assistant: &str| TurnRecord {
            exec_turn_id: None,
            turn_id: id.into(),
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: "reviewer".into(), // SAME role for both sessions
            user: String::new(),
            assistant: assistant.into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        };
        append_turn(project_dir, "s1", &mk("t1", "from-s1")).unwrap();
        append_turn(project_dir, "s2", &mk("t2", "from-s2")).unwrap();

        let only_s1 = collect_session_turns(project_dir, "s1", 100, None).events;
        assert_eq!(
            only_s1.len(),
            1,
            "sid1 history must not include sid2's turn"
        );
        assert_eq!(only_s1[0]["turn_id"], "t1");
        assert_eq!(only_s1[0]["assistant"], "from-s1");

        let only_s2 = collect_session_turns(project_dir, "s2", 100, None).events;
        assert_eq!(
            only_s2.len(),
            1,
            "sid2 history must not include sid1's turn"
        );
        assert_eq!(only_s2[0]["turn_id"], "t2");
        assert_eq!(only_s2[0]["assistant"], "from-s2");
    }

    #[test]
    fn turn_to_event_carries_user_and_assistant() {
        let turn = TurnRecord {
            exec_turn_id: None,
            turn_id: "t9".into(),
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: "cto".into(),
            user: "spawn a reviewer".into(),
            assistant: "done — s2".into(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: vec![],
            attachments: vec![patele_harness::execution::turns_mirror::AttachmentRef {
                id: "1780000000000-chart.png".into(),
                name: "chart.png".into(),
                kind: patele_harness::execution::turns_mirror::AttachmentRefKind::Image,
                size: 42,
            }],
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        };
        let ev = turn_to_event(&turn);
        assert_eq!(ev["turn_id"], "t9");
        assert_eq!(ev["role"], "cto");
        assert_eq!(ev["user"], "spawn a reviewer");
        assert_eq!(ev["assistant"], "done — s2");
        assert_eq!(ev["attachments"][0]["id"], "1780000000000-chart.png");
        assert_eq!(ev["attachments"][0]["kind"], "image");
        assert!(ev["attachments"][0].get("path").is_none());
    }

    /// Build a minimal [`GatewayEvent`] with the given `sid` for filter tests.
    fn gw_event(sid: Option<&str>) -> GatewayEvent {
        use patele_im::gateway::GatewayEventKind;
        GatewayEvent {
            interim: false,
            id: "e1".into(),
            channel: "web".into(),
            chat_id: "web-api".into(),
            thread_ts: None,
            content: "hi".into(),
            kind: GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: sid.map(str::to_string),
            slug: None,
        }
    }

    #[test]
    fn event_matches_sid_keeps_target_drops_others() {
        // Target sid passes; a different sid and a None sid are dropped — the
        // cross-stage SSE filter key.
        assert!(event_matches_sid(&gw_event(Some("s1")), "s1"));
        assert!(!event_matches_sid(&gw_event(Some("s2")), "s1"));
        assert!(!event_matches_sid(&gw_event(None), "s1"));
    }

    /// v0.8.19 — the 👀 ack `Reaction` is IM-only: even when it carries a
    /// matching `sid`, the SSE stream drops it via `is_im_only_event` so the
    /// web SSE contract is unchanged (web has its own UI). Answer/Progress/
    /// Activity are NOT IM-only and still flow.
    #[test]
    fn reaction_event_is_im_only_and_dropped_from_sse() {
        use patele_im::gateway::GatewayEventKind;
        let mut reaction = gw_event(Some("s1"));
        reaction.kind = GatewayEventKind::Reaction {
            message_id: "tg-555".into(),
            on: true,
        };
        assert!(
            is_im_only_event(&reaction),
            "a Reaction event must be IM-only (dropped from web SSE)"
        );
        // The SSE filter combines sid-match AND not-im-only: a reaction with a
        // matching sid is still dropped.
        assert!(event_matches_sid(&reaction, "s1"));
        assert!(
            event_matches_sid(&reaction, "s1") && is_im_only_event(&reaction),
            "matches sid but is im-only → the filter drops it"
        );
        // A normal Answer is NOT im-only (still emitted).
        assert!(!is_im_only_event(&gw_event(Some("s1"))));
    }

    #[test]
    fn session_event_maps_answer_and_progress() {
        use patele_im::gateway::GatewayEventKind;
        // Answer → kind "answer", sid + content carried, no `done` key.
        let answer = session_event_payload(&gw_event(Some("s1")));
        assert_eq!(answer["kind"], "answer");
        assert_eq!(answer["sid"], "s1");
        assert_eq!(answer["content"], "hi");
        assert!(answer.get("done").is_none());
        // No options ⇒ no token / no options key.
        assert!(answer.get("options").is_none());
        assert!(answer.get("token").is_none());

        // Finalizing progress → kind "progress" + done:true.
        let mut prog = gw_event(Some("s1"));
        prog.kind = GatewayEventKind::Progress {
            status_key: "s1-0".into(),
            done: true,
        };
        let prog = session_event_payload(&prog);
        assert_eq!(prog["kind"], "progress");
        assert_eq!(prog["done"], true);
    }

    /// #209 — `interim` is said only when true: an answer a running turn
    /// delivered on its way. Every other answer (no field) ends the exchange,
    /// whether or not it carries a status.
    #[test]
    fn session_event_marks_only_an_interim_answer() {
        let mut interim = gw_event(Some("s1"));
        interim.interim = true;
        assert_eq!(session_event_payload(&interim)["interim"], true);
        let plain = session_event_payload(&gw_event(Some("s1")));
        assert!(plain.get("interim").is_none(), "{plain}");
    }

    /// WEB-TS-1 — every frame carries a server-side `ts` in the same RFC 3339
    /// (`…Z`) shape the mirrored `TurnRecord.ts` writes into turns.jsonl, so a
    /// live row and a history row share one clock/format.
    #[test]
    fn session_event_carries_server_ts() {
        let before = chrono::Utc::now();
        let payload = session_event_payload(&gw_event(Some("s1")));
        let after = chrono::Utc::now();
        let ts = payload["ts"].as_str().expect("ts is a string");
        assert!(ts.ends_with('Z'), "UTC Z-suffixed like turns.jsonl: {ts}");
        let parsed = chrono::DateTime::parse_from_rfc3339(ts).expect("ts parses as RFC 3339");
        let parsed = parsed.with_timezone(&chrono::Utc);
        assert!(
            before <= parsed && parsed <= after,
            "ts {ts} stamps the payload build, between {before} and {after}"
        );
    }

    #[test]
    fn session_event_carries_only_attachment_reference_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("chart.png");
        std::fs::write(&source, b"png").unwrap();
        let mut event = gw_event(Some("s1"));
        event.content.clear();
        event.attachments.push(patele_im::transport::OutboundFile {
            id: "1780000000000-chart.png".into(),
            size: 3,
            path: source.to_string_lossy().into_owned(),
            caption: None,
            kind: patele_im::transport::OutboundFileKind::Photo,
        });

        let payload = session_event_payload(&event);
        assert_eq!(payload["attachments"][0]["id"], "1780000000000-chart.png");
        assert_eq!(payload["attachments"][0]["name"], "chart.png");
        assert_eq!(payload["attachments"][0]["kind"], "image");
        assert_eq!(payload["attachments"][0]["size"], 3);
        let wire = payload.to_string();
        assert!(!wire.contains(source.to_string_lossy().as_ref()));
        assert!(!wire.contains("base64"));
    }

    #[test]
    fn session_event_serializes_capacity_eviction_lifecycle() {
        use patele_im::gateway::GatewayEventKind;
        let mut ev = gw_event(Some("s4"));
        ev.kind = GatewayEventKind::SessionLifecycle {
            state: "evicted".into(),
            reason: "capacity".into(),
        };
        let payload = session_event_payload(&ev);
        assert_eq!(payload["kind"], "session_lifecycle");
        assert_eq!(payload["state"], "evicted");
        assert_eq!(payload["reason"], "capacity");
    }

    #[test]
    fn session_event_serializes_lightweight_scheduled_invalidation() {
        let mut ev = gw_event(Some("s4"));
        ev.content.clear();
        ev.kind = patele_im::gateway::GatewayEventKind::ScheduledChanged;
        let payload = session_event_payload(&ev);
        assert_eq!(payload["kind"], "scheduled_changed");
        assert_eq!(payload["sid"], "s4");
        assert_eq!(payload["content"], "");
        assert!(payload.get("items").is_none());
    }

    /// v0.8.19 — a structured `Activity` event serializes `kind:"activity"`
    /// plus the nested `activity` object (kind / name / summary / status /
    /// item_id) the web chat renders as an activity card. IM never reaches
    /// this branch (strict no-op arm), so this is purely the web wire shape.
    #[test]
    fn session_event_serializes_activity() {
        use patele_im::gateway::{ActivityKind, ActivityStatus, GatewayEventKind, SessionActivity};
        let mut ev = gw_event(Some("s3"));
        ev.content = "Bash(ls -la)".into();
        ev.kind = GatewayEventKind::Activity {
            status_key: "s3-0".into(),
            activity: SessionActivity {
                kind: ActivityKind::ToolCall,
                name: "Bash".into(),
                summary: "Bash(ls -la)".into(),
                status: ActivityStatus::Started,
                item_id: "t1".into(),
                step_id: "9f-1-t1".into(),
            },
        };
        let payload = session_event_payload(&ev);
        assert_eq!(payload["kind"], "activity");
        assert_eq!(payload["sid"], "s3");
        // The human content line mirrors the summary.
        assert_eq!(payload["content"], "Bash(ls -la)");
        // No `done` key on an activity frame.
        assert!(payload.get("done").is_none());
        // The nested structured activity (snake_case enums via serde).
        let act = &payload["activity"];
        assert_eq!(act["kind"], "tool_call");
        assert_eq!(act["name"], "Bash");
        assert_eq!(act["summary"], "Bash(ls -la)");
        assert_eq!(act["status"], "started");
        assert_eq!(act["item_id"], "t1");
        // What the step inspector fetches the full record by.
        assert_eq!(act["step_id"], "9f-1-t1");
    }

    /// No session is mid-turn as far as the daemon knows — the file verdict
    /// stands alone (what a daemonless reader sees too).
    fn no_live_turns() -> std::collections::HashMap<String, patele_core::stall::LiveTurn> {
        std::collections::HashMap::new()
    }

    fn one_live_turn(
        sid: &str,
        live: patele_core::stall::LiveTurn,
    ) -> std::collections::HashMap<String, patele_core::stall::LiveTurn> {
        std::collections::HashMap::from([(sid.to_string(), live)])
    }

    fn test_projection(
        paths: &patele_core::PatelePaths,
    ) -> std::sync::Arc<patele_im::progress_projection::ProgressProjection> {
        patele_im::progress_projection::ProgressProjection::new(paths.clone())
    }

    fn view(sid: &str) -> SessionView {
        SessionView {
            driveable: true,
            residency: "resident".to_string(),
            detached: None,
            context_pct: None,
            sid: sid.into(),
            project: "demo".into(),
            role: "cto".into(),
            vendor: "pi".into(),
            permission_mode: "skip".into(),
            protocol: "stream-json".into(),
            host: "local".into(),
            current: true,
            status: "live".into(),
            last_activity_seconds: None,
            created_at: String::new(),
            last_active: String::new(),
            title: None,
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            model: None,
            parent_sid: None,
            delegation_depth: 0,
        }
    }

    /// The reported bug, from the web end: a session whose turn is in flight
    /// must not read `idle` just because the project's progress stream told the
    /// reader nothing (unreadable / rotated / no event for this sid yet). Green
    /// here is what made the SPA rail and IM `/status` disagree.
    #[test]
    fn live_turn_keeps_a_mid_turn_session_honest_when_the_stream_says_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        write_project_state(&paths, "demo");
        let projection = test_projection(&paths);
        let mut views = vec![view("s1")];

        // No progress stream at all → the file verdict is a bare "idle".
        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "idle");

        views[0].status = "live".into();
        apply_progress_activity_status(
            &projection,
            "demo",
            &mut views,
            &one_live_turn(
                "s1",
                patele_core::stall::LiveTurn {
                    silent_seconds: 3,
                    elapsed_seconds: 42,
                    stuck_after_seconds: 300,
                    started_at: std::time::Instant::now(),
                },
            ),
        );
        assert_eq!(views[0].status, "working");
        assert_eq!(views[0].last_activity_seconds, None);
    }

    /// A project missing from the catalog used to short-circuit the whole
    /// replacement, leaving the gateway's `"live"` hint — a green dot on a
    /// surface whose job is to say what the session is doing.
    #[test]
    fn unknown_project_still_reports_a_real_activity_not_live() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        let projection = test_projection(&paths);
        let mut views = vec![view("s1")];
        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "idle");
    }

    #[test]
    fn progress_activity_status_uses_projection_backed_classifier() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        write_project_state(&paths, "demo");
        let projection = test_projection(&paths);
        let mut views = vec![SessionView {
            driveable: true,
            residency: "resident".to_string(),
            detached: None,
            context_pct: None,
            sid: "s1".into(),
            project: "demo".into(),
            role: "cto".into(),
            vendor: "pi".into(),
            permission_mode: "skip".into(),
            protocol: "stream-json".into(),
            host: "local".into(),
            current: true,
            status: "live".into(),
            last_activity_seconds: None,
            created_at: String::new(),
            last_active: String::new(),
            title: None,
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            model: None,
            parent_sid: None,
            delegation_depth: 0,
        }];

        let stale_completed = serde_json::json!({
            "event": patele_core::progress::CHAT_TURN_COMPLETED,
            "ts": (chrono::Utc::now() - chrono::Duration::minutes(20)).to_rfc3339(),
        });
        patele_core::progress::append_event(&paths.progress_jsonl("demo"), &stale_completed)
            .unwrap();
        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "idle");
        assert!(views[0].last_activity_seconds.is_some());

        let timeout = serde_json::json!({
            "event": patele_core::progress::CHAT_TURN_TIMEOUT,
            "stuck": true,
            "ts": chrono::Utc::now().to_rfc3339(),
        });
        patele_core::progress::append_event(&paths.progress_jsonl("demo"), &timeout).unwrap();
        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "stuck");
    }

    #[test]
    fn progress_activity_status_prefers_sid_specific_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        write_project_state(&paths, "demo");
        let projection = test_projection(&paths);
        let mut views = vec![
            SessionView {
                driveable: true,
                residency: "resident".to_string(),
                detached: None,
                context_pct: None,
                sid: "s1".into(),
                project: "demo".into(),
                role: "cto".into(),
                vendor: "pi".into(),
                permission_mode: "skip".into(),
                protocol: "stream-json".into(),
                host: "local".into(),
                current: true,
                status: "live".into(),
                last_activity_seconds: None,
                created_at: String::new(),
                last_active: String::new(),
                title: None,
                turn_count: 0,
                cost_usd: None,
                tokens_total: None,
                model: None,
                parent_sid: None,
                delegation_depth: 0,
            },
            SessionView {
                driveable: true,
                residency: "resident".to_string(),
                detached: None,
                context_pct: None,
                sid: "s2".into(),
                project: "demo".into(),
                role: "qa".into(),
                vendor: "pi".into(),
                permission_mode: "skip".into(),
                protocol: "stream-json".into(),
                host: "local".into(),
                current: false,
                status: "live".into(),
                last_activity_seconds: None,
                created_at: String::new(),
                last_active: String::new(),
                title: None,
                turn_count: 0,
                cost_usd: None,
                tokens_total: None,
                model: None,
                parent_sid: None,
                delegation_depth: 0,
            },
        ];

        patele_core::progress::append_event(
            &paths.progress_jsonl("demo"),
            &serde_json::json!({
                "event": patele_core::progress::CHAT_TURN_COMPLETED,
                "sid": "s1",
                "ts": (chrono::Utc::now() - chrono::Duration::minutes(20)).to_rfc3339(),
            }),
        )
        .unwrap();
        patele_core::progress::append_event(
            &paths.progress_jsonl("demo"),
            &serde_json::json!({
                "event": patele_core::progress::CHAT_TURN_TIMEOUT,
                "sid": "s2",
                "stuck": true,
                "ts": chrono::Utc::now().to_rfc3339(),
            }),
        )
        .unwrap();

        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "idle");
        assert!(views[0].last_activity_seconds.unwrap() >= 60);
        assert_eq!(views[1].status, "stuck");
        assert!(views[1].last_activity_seconds.unwrap() < 60);
    }

    #[test]
    fn progress_activity_status_hides_age_while_working() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        write_project_state(&paths, "demo");
        let projection = test_projection(&paths);
        let mut views = vec![SessionView {
            driveable: true,
            residency: "resident".to_string(),
            detached: None,
            context_pct: None,
            sid: "s1".into(),
            project: "demo".into(),
            role: "cto".into(),
            vendor: "pi".into(),
            permission_mode: "skip".into(),
            protocol: "stream-json".into(),
            host: "local".into(),
            current: true,
            status: "live".into(),
            last_activity_seconds: None,
            created_at: String::new(),
            last_active: String::new(),
            title: None,
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            model: None,
            parent_sid: None,
            delegation_depth: 0,
        }];

        patele_core::progress::append_event(
            &paths.progress_jsonl("demo"),
            &serde_json::json!({
                "event": patele_core::progress::CHAT_TURN_USER_PROMPT,
                "sid": "s1",
                "ts": chrono::Utc::now().to_rfc3339(),
            }),
        )
        .unwrap();

        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "working");
        assert_eq!(views[0].last_activity_seconds, None);
    }

    #[test]
    fn progress_activity_status_marks_old_non_idle_event_stale() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = test_paths(tmp.path());
        write_project_state(&paths, "demo");
        let projection = test_projection(&paths);
        let mut views = vec![SessionView {
            driveable: true,
            residency: "resident".to_string(),
            detached: None,
            context_pct: None,
            sid: "s1".into(),
            project: "demo".into(),
            role: "cto".into(),
            vendor: "pi".into(),
            permission_mode: "skip".into(),
            protocol: "stream-json".into(),
            host: "local".into(),
            current: true,
            status: "live".into(),
            last_activity_seconds: None,
            created_at: String::new(),
            last_active: String::new(),
            title: None,
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            model: None,
            parent_sid: None,
            delegation_depth: 0,
        }];

        patele_core::progress::append_event(
            &paths.progress_jsonl("demo"),
            &serde_json::json!({
                "event": patele_core::progress::CHAT_TURN_USER_PROMPT,
                "sid": "s1",
                "ts": (chrono::Utc::now()
                    - chrono::Duration::seconds(patele_core::stall::STALL_WARN_SECONDS as i64))
                .to_rfc3339(),
            }),
        )
        .unwrap();

        apply_progress_activity_status(&projection, "demo", &mut views, &no_live_turns());
        assert_eq!(views[0].status, "stale");
        assert!(
            views[0].last_activity_seconds.unwrap() >= patele_core::stall::STALL_WARN_SECONDS - 1
        );
    }

    #[test]
    fn collect_session_turns_missing_file_is_empty() {
        // Absent turns.jsonl is the legitimate first-turn case → empty (200),
        // not an error. The journal facade returns an empty tail for a missing file.
        // v0.8.8 F1 — keyed by sid (the never-spawned `s99` has no mirror yet).
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(collect_session_turns(tmp.path(), "s99", 100, None)
            .events
            .is_empty());
    }

    fn test_paths(root: &std::path::Path) -> patele_core::PatelePaths {
        patele_core::PatelePaths {
            root: root.join(".patele"),
            projects_root: root.join("projects"),
        }
    }

    fn write_project_state(paths: &patele_core::PatelePaths, slug: &str) {
        let state_path = paths.project_state(slug);
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        let state = patele_core::ProjectState::initial(slug.to_string());
        std::fs::write(state_path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    }

    // ── v0.8.22 P1 (review §3.1-3) — SSE Last-Event-ID / reseed ────────────

    #[test]
    fn parse_last_event_id_prefers_header_over_query() {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "42".parse().unwrap());
        let query = SessionEventsQuery {
            last_event_id: Some("7".to_string()),
        };
        assert_eq!(parse_last_event_id(&headers, &query), Some(42));
    }

    #[test]
    fn parse_last_event_id_falls_back_to_query() {
        let headers = HeaderMap::new();
        let query = SessionEventsQuery {
            last_event_id: Some("7".to_string()),
        };
        assert_eq!(parse_last_event_id(&headers, &query), Some(7));
    }

    #[test]
    fn parse_last_event_id_absent_or_unparseable_is_none() {
        let headers = HeaderMap::new();
        assert_eq!(
            parse_last_event_id(
                &headers,
                &SessionEventsQuery {
                    last_event_id: None
                }
            ),
            None
        );
        assert_eq!(
            parse_last_event_id(
                &headers,
                &SessionEventsQuery {
                    last_event_id: Some("not-a-number".to_string())
                }
            ),
            None
        );
    }

    #[tokio::test]
    async fn scheduled_rest_create_list_and_cancel() {
        let tmp = tempfile::TempDir::new().unwrap();
        let app = test_app_with_gateway(tmp.path());
        let sid = app
            .gateway
            .as_ref()
            .unwrap()
            .lock()
            .await
            .create_session_api(
                "demo".into(),
                String::new(),
                AgentVendor::Pi,
                PermissionMode::Skip,
            )
            .await
            .unwrap()
            .sid;
        let identity = crate::auth::Identity::admin();

        let created = handle_create_scheduled(
            State(app.clone()),
            Extension(identity.clone()),
            Path(sid.clone()),
            Json(CreateScheduledRequest {
                text: "run the checks".into(),
                send_at: None,
                when: Some("+30m".into()),
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);

        let listed = handle_list_scheduled(
            State(app.clone()),
            Extension(identity.clone()),
            Path(sid.clone()),
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        assert_eq!(
            app.gateway
                .as_ref()
                .unwrap()
                .lock()
                .await
                .scheduled_items_for_sid(&sid)
                .unwrap()
                .len(),
            1
        );

        let cancelled = handle_cancel_scheduled(
            State(app.clone()),
            Extension(identity),
            Path((sid.clone(), "d1".into())),
        )
        .await;
        assert_eq!(cancelled.status(), StatusCode::OK);
        assert!(app
            .gateway
            .as_ref()
            .unwrap()
            .lock()
            .await
            .scheduled_items_for_sid(&sid)
            .unwrap()
            .is_empty());
    }

    /// A minimal `HarnessAdapter` never actually invoked by these tests —
    /// `Gateway::new_with_factory` requires a factory, but none of the
    /// `build_catchup_entries` tests spawn a session through it.
    struct RingTestAdapter;

    #[async_trait::async_trait]
    impl patele_harness::HarnessAdapter for RingTestAdapter {
        fn name(&self) -> &'static str {
            "ring-test-adapter"
        }
        fn vendor(&self) -> AgentVendor {
            AgentVendor::Pi
        }
        async fn start_thread(
            &self,
            _spec: &patele_harness::AgentSpecBrief,
            ctx: &patele_harness::SpawnCtx,
        ) -> Result<patele_harness::ThreadHandle, patele_harness::HarnessError> {
            Ok(patele_harness::ThreadHandle {
                vendor: AgentVendor::Pi,
                mode: patele_harness::ExecutionMode::Chat,
                identity: format!("test-{}", ctx.sid),
                started_at: chrono::Utc::now(),
                raw_extras: serde_json::json!({}),
            })
        }
        async fn submit_turn(
            &self,
            _h: &patele_harness::ThreadHandle,
            _input: patele_harness::TurnInput,
        ) -> Result<patele_harness::TurnId, patele_harness::HarnessError> {
            unimplemented!("not exercised by these tests")
        }
        async fn submit_turn_routed(
            &self,
            _h: &patele_harness::ThreadHandle,
            _input: patele_harness::TurnInput,
            _routing: patele_harness::TurnRouting,
        ) -> Result<patele_harness::TurnSubmission, patele_harness::HarnessError> {
            unimplemented!("not exercised by these tests")
        }
        async fn rebuild_tool_surface(
            &self,
            _h: &patele_harness::ThreadHandle,
        ) -> Result<patele_harness::ToolSurfaceRebuild, patele_harness::HarnessError> {
            // Test double: no tool face to rebuild.
            Ok(patele_harness::ToolSurfaceRebuild::RespawnRequired {
                reason: "test double".to_string(),
            })
        }

        fn event_attachment(&self) -> patele_harness::EventAttachment {
            // Scripted test stream: one-shot. Re-attaching would replay
            // the script, which is exactly what `Rebuildable` forbids.
            patele_harness::EventAttachment::OneShot
        }

        fn events(
            &self,
            _h: &patele_harness::ThreadHandle,
        ) -> futures::stream::BoxStream<'static, patele_harness::ThreadEvent> {
            Box::pin(futures::stream::empty())
        }
        async fn resume_thread(
            &self,
            _persistent_id: &str,
        ) -> Result<patele_harness::ThreadHandle, patele_harness::HarnessError> {
            unimplemented!("not exercised by these tests")
        }
        async fn close_thread(
            &self,
            _h: &patele_harness::ThreadHandle,
        ) -> Result<(), patele_harness::HarnessError> {
            Ok(())
        }
        async fn handle_directive(
            &self,
            _h: &patele_harness::ThreadHandle,
            _d: patele_harness::Directive,
        ) -> Result<patele_harness::DirectiveOutcome, patele_harness::HarnessError> {
            unimplemented!("not exercised by these tests")
        }
        async fn thread_status(
            &self,
            _h: &patele_harness::ThreadHandle,
        ) -> Result<patele_harness::ThreadStatus, patele_harness::HarnessError> {
            Ok(patele_harness::ThreadStatus::default())
        }
    }

    /// An `AppState` with a real (but session-less) gateway attached, so
    /// `build_catchup_entries`'s `app.gateway`/`app.session_ring` paths are
    /// exercised for real (spawns the ring feeder too, harmlessly idle since
    /// nothing ever turns through this gateway).
    fn test_app_with_gateway(tmp: &std::path::Path) -> AppState {
        let paths = test_paths(tmp);
        let factory = std::sync::Arc::new(|_vendor, _protocol| {
            std::sync::Arc::new(RingTestAdapter)
                as std::sync::Arc<dyn patele_harness::HarnessAdapter + Send + Sync>
        });
        let gateway = patele_im::gateway::Gateway::new_with_factory(
            factory,
            "demo",
            paths.projects_root.join("demo"),
        );
        AppState::new(paths).with_gateway_owned(gateway)
    }

    /// No pending, no ring data ⇒ nothing to catch up on.
    #[tokio::test]
    async fn build_catchup_entries_empty_when_nothing_pending_or_buffered() {
        let tmp = tempfile::TempDir::new().unwrap();
        let app = test_app_with_gateway(tmp.path());
        assert!(build_catchup_entries(&app, "s1", None).await.is_empty());
        assert!(build_catchup_entries(&app, "s1", Some(0)).await.is_empty());
    }

    /// A reconnect with `last_id` replays the ring gap for that sid only.
    #[tokio::test]
    async fn build_catchup_entries_replays_the_ring_gap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let app = test_app_with_gateway(tmp.path());
        let ans = |id: &str, sid: &str| GatewayEvent {
            interim: false,
            id: id.to_string(),
            channel: "web".into(),
            chat_id: "web-api".into(),
            thread_ts: None,
            content: id.to_string(),
            kind: patele_im::gateway::GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: None,
        };
        app.session_ring.record("s1", ans("a", "s1"));
        let since = app.session_ring.record("s1", ans("b", "s1"));
        app.session_ring.record("s1", ans("c", "s1"));
        // A different sid's traffic must not leak into s1's replay.
        app.session_ring.record("s2", ans("z", "s2"));

        let entries = build_catchup_entries(&app, "s1", Some(since)).await;
        let ids: Vec<&str> = entries.iter().map(|(_, ev)| ev.id.as_str()).collect();
        assert_eq!(ids, vec!["c"]);
    }

    /// The form -> SpawnTuning contract: both facets reach the vendor verbatim.
    /// pi-only: the vendor matrix collapsed to the single remaining vendor, so
    /// the per-vendor loop is now a positive/negative pair on pi. An explicit
    /// `effort` must survive: this entry point used to zero it for some
    /// vendors, so an explicit effort looked accepted (201 + a live sid) while
    /// the session actually ran at the vendor default.
    #[test]
    fn spawn_tuning_from_form_passes_model_and_effort_through() {
        // Positive: explicit model + effort reach the tuning verbatim.
        let t = spawn_tuning_from_form(
            AgentVendor::Pi,
            Some("anthropic/claude-sonnet-4-5".into()),
            Some("high".into()),
            Some("ptc".into()),
        );
        assert_eq!(t.model.as_deref(), Some("anthropic/claude-sonnet-4-5"));
        assert_eq!(
            t.effort.as_deref(),
            Some("high"),
            "the vendor owns the effort verdict, patele must not pre-empt it"
        );

        // Negative: omission stays omission. Absence is how a caller asks for
        // the vendor default, and it must never be back-filled here.
        let t = spawn_tuning_from_form(AgentVendor::Pi, None, None, None);
        assert_eq!(t.model, None);
        assert_eq!(t.effort, None);
    }
    #[test]
    fn streaming_delta_payload_is_kind_delta_with_content() {
        use patele_im::gateway::GatewayEventKind;
        let mut ev = gw_event(Some("s1"));
        ev.id = String::new();
        ev.kind = GatewayEventKind::Delta;
        ev.content = "tok".into();
        let payload = session_event_payload(&ev);
        assert_eq!(payload["kind"], "delta");
        assert_eq!(payload["sid"], "s1");
        assert_eq!(payload["content"], "tok");
        assert!(payload.get("done").is_none());
        assert!(!is_im_only_event(&ev));
        assert!(event_matches_sid(&ev, "s1"));
    }
}
