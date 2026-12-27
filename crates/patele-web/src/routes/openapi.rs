//! v0.8.7 W5 (Item E) — OpenAPI auto-docs for the `/api/v1` surface.
//!
//! **Single source of truth (anti-drift).** Every `/api/v1` handler is
//! registered here exactly once through [`utoipa_axum::router::OpenApiRouter`]
//! via the [`utoipa_axum::routes`] macro. That macro reads each handler's
//! `#[utoipa::path(...)]` annotation and registers BOTH the axum route
//! (method + path) AND the matching OpenAPI operation from the same call —
//! so a route cannot exist without a spec entry, and a spec entry cannot
//! exist without a route. [`api_v1_router`] then [`OpenApiRouter::split_for_parts`]s
//! into the live `Router<AppState>` (merged by [`super::stateful_router`])
//! and the [`utoipa::openapi::OpenApi`] document (served at
//! `/api/v1/openapi.json` + rendered by Scalar at `/api/docs`).
//!
//! Co-pathed handlers (different HTTP methods on one path — e.g. `GET` +
//! `POST /api/v1/projects`) are passed together to one [`routes!`] call so
//! they merge into a single route entry, mirroring how the old per-module
//! `Router::route(path, get(a).post(b))` registrations worked.
//!
//! **Auth.** The spec + Scalar UI are mounted on the stateful router, so
//! the existing `auth::auth_layer` web-token gate applies to them exactly
//! like every other `/api/v1` route (DE.3 — consistent, no public spec).

use axum::response::IntoResponse;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use utoipa_scalar::{Scalar, Servable};

use crate::state::AppState;

/// Route at which the generated spec is served (inside the auth gate).
pub const OPENAPI_JSON_PATH: &str = "/api/v1/openapi.json";
/// Route at which the Scalar interactive UI is served (inside the auth gate).
pub const DOCS_PATH: &str = "/api/docs";
/// Route at which the **vendored** Scalar standalone JS is served (inside the
/// auth gate, same-origin so the auth cookie carries). See [`SCALAR_JS`].
pub const SCALAR_JS_PATH: &str = "/api/docs/scalar-standalone.js";

/// v0.8.7 review-fix (R-M5) — the upstream `@scalar/api-reference` standalone
/// build, **vendored** into the binary instead of pulled from
/// `cdn.jsdelivr.net` at page load. patele's product target is a
/// self-hosted / air-gapped daemon (LAN NAS, firewalled box); a third-party
/// CDN `<script>` made `/api/docs` blank offline AND was an unpinned
/// supply-chain + CSP liability. The file is committed under
/// `crates/patele-web/assets/scalar-standalone.js` and served from
/// [`SCALAR_JS_PATH`]; `scalar_docs_html` points the page `<script src>` at
/// that local route, so the docs UI has **zero external hosts**.
///
/// Pinned version: **`@scalar/api-reference@1.58.0`** (`dist/browser/
/// standalone.js`). Refresh = chore: re-fetch the pinned tarball build and
/// overwrite the vendored file (mirrors the `workflow_templates/` vendoring
/// pattern). The standalone build
/// auto-bootstraps from the `<script id="api-reference" type="application/
/// json">` spec block on load (`window.Scalar` self-init).
pub const SCALAR_JS: &str = include_str!("../../assets/scalar-standalone.js");

/// The pinned upstream version of the vendored Scalar build (for the
/// `patele doctor` / refresh chore + a test assertion).
pub const SCALAR_VERSION: &str = "1.58.0";

/// Build the self-hosted Scalar docs HTML for [`DOCS_PATH`]. Same structure
/// as utoipa-scalar's default template (a `<script id="api-reference"
/// type="application/json">$spec</script>` block the standalone build
/// auto-initializes from) EXCEPT the loader `<script src>` points at the
/// local [`SCALAR_JS_PATH`] route — never an external CDN. The `$spec`
/// placeholder is substituted by `Scalar::to_html` at serve time.
fn scalar_docs_html() -> String {
    format!(
        r#"<!doctype html>
<html>
<head>
    <title>patele API reference</title>
    <meta charset="utf-8"/>
    <meta name="viewport" content="width=device-width, initial-scale=1"/>
</head>
<body>
<script id="api-reference" type="application/json">
    $spec
</script>
<script src="{SCALAR_JS_PATH}"></script>
</body>
</html>
"#
    )
}

/// `GET {SCALAR_JS_PATH}` — serve the vendored Scalar standalone JS with a
/// long-lived immutable cache (the bytes change only on a version bump). No
/// external fetch; fully offline.
async fn serve_scalar_js() -> impl IntoResponse {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/javascript; charset=utf-8"),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        SCALAR_JS,
    )
}

/// Top-level OpenAPI metadata. Operations are contributed by the
/// per-handler `#[utoipa::path]` registrations in [`api_v1_router`]
/// (`nest`/`merge` collects them), NOT by a static `paths(...)` list — so
/// this derive only carries the info block + tags.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "patele resource API",
        description = "The `/api/v1` resource surface: capabilities, projects, \
                       sessions (+ turn / events / stop), and workflow panels. \
                       Auth: the same web-token gate as every other `/api/v1` route \
                       (`Authorization: Bearer patele:<hex>` or the `patele_token` cookie) — \
                       a web token authenticates THIS surface only. \
                       Also available (not REST / not in this spec): `POST /mcp` — \
                       streamable HTTP MCP, which takes neither of the above: a managed \
                       session's own `patele-sid:<sid>:<secret>`, or an enrolled client's \
                       `patele-enroll:<id>:<secret>` plus the `Mcp-Session-Id` issued at \
                       `initialize`.",
        version = env!("CARGO_PKG_VERSION"),
    ),
    tags(
        (name = "capabilities", description = "Harness vendor probe"),
        (name = "models", description = "Spawn-tuning discovery: per-vendor observed model ids + reasoning-effort ladders (advisory affordance, never a spawn allowlist)"),
        (name = "hosts", description = "Host registry + pi report (local + satellites: join-token/join; reverse control channel + exec dial-back ride WS at /hosts/channel and /hosts/exec/{nonce})"),
        (name = "users", description = "Per-user web account management (admin-gated; list, create, reset password, delete)"),
        (name = "projects", description = "Project lifecycle + detail"),
        (name = "sessions", description = "Live gateway sessions (spawn / turn / events / stop)"),
        (name = "workflow", description = "Project progress/cost dashboard panels (artifacts / cost / jobs)"),
        (name = "agents", description = "Global SSE feed used by the session rail lifecycle refresher"),
        (name = "auth", description = "Web-token introspection"),
    ),
)]
struct ApiDoc;

/// Build the `/api/v1` [`OpenApiRouter`] with every handler registered
/// once (single source of truth). Split into `(Router, OpenApi)` by
/// [`api_v1_router`].
fn build_api_v1() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        // capabilities
        .routes(routes!(super::capabilities::handle_capabilities))
        // Account logins: the browser's way in (password -> session cookie).
        .routes(routes!(super::auth::handle_login))
        .routes(routes!(super::auth::handle_logout))
        .routes(routes!(super::auth::handle_me))
        .routes(routes!(super::auth::handle_change_password))
        // spawn-tuning discovery — the affordance side of `POST .../sessions`
        // taking `model` + `effort` (no project named, so no project ACL).
        .routes(routes!(super::models::handle_models))
        // Settings “重新加载”: re-probe Pi's own model list (the web peer of
        // Pi's `/reload`) and rewrite the catalog file.
        .routes(routes!(super::models::handle_reload))
        // Host-keyed pi report (list / detail).
        .routes(routes!(super::hosts::handle_hosts))
        .routes(routes!(super::hosts::handle_host_detail))
        // TEAM-5 — deregister a satellite (drop its registry record).
        .routes(routes!(super::hosts::handle_host_remove))
        // v0.8.24 Track D — multi-host join / mint. GET (read newest valid)
        // + POST (mint) share `/hosts/join-token`. (The satellite keepalive
        // is no longer HTTP: reports ride the reverse `patele-host.v1` WS
        // control channel, mounted as a plain route in `api_v1_router`.)
        .routes(routes!(
            super::hosts::handle_mint_join_token,
            super::hosts::handle_get_join_token
        ))
        .routes(routes!(super::hosts::handle_host_join))
        // v0.8.18 档1 — per-user web tenant management (admin-gated)
        .routes(routes!(
            super::users::handle_create_user,
            super::users::handle_list_users
        ))
        .routes(routes!(super::users::handle_delete_user))
        // Admin-issued password reset (forces a change at next login).
        .routes(routes!(super::users::handle_reset_user_password))
        .routes(routes!(super::api_v1::handle_me))
        // projects — GET list + POST create share `/api/v1/projects`;
        // GET detail + DELETE share `/api/v1/projects/{slug}`.
        .routes(routes!(
            super::api_v1::handle_projects,
            super::projects::handle_create_project
        ))
        .routes(routes!(
            super::api_v1::handle_project,
            super::projects::handle_delete_project
        ))
        .routes(routes!(super::api_v1::handle_session))
        // workflow panels
        .routes(routes!(super::api_v1::handle_artifact_queue))
        .routes(routes!(super::api_v1::handle_artifact_status))
        .routes(routes!(super::api_v1::handle_cost_history))
        .routes(routes!(super::api_v1::handle_active_sessions))
        .routes(routes!(super::api_v1::handle_active_sessions_aggregate))
        // composer attachments — project uploads
        .routes(routes!(super::uploads::handle_project_upload))
        .routes(routes!(super::uploads::handle_get_project_upload))
        // sessions (gateway spine) — GET list + POST create share the path.
        .routes(routes!(
            super::sessions_api::handle_list_sessions,
            super::sessions_api::handle_create_session
        ))
        // v0.8.22 P1 — GET history + PATCH rename share `/api/v1/sessions/{sid}`.
        .routes(routes!(
            super::sessions_api::handle_session_history,
            super::sessions_api::handle_patch_session,
            super::sessions_api::handle_delete_session
        ))
        .routes(routes!(super::sessions_api::handle_session_status))
        .routes(routes!(super::sessions_api::handle_session_turn))
        .routes(routes!(super::files::handle_files))
        .routes(routes!(super::files::handle_file))
        .routes(routes!(super::files::handle_file_download))
        .routes(routes!(super::files::handle_file_upload))
        .routes(routes!(super::files::handle_mint_preview))
        .routes(routes!(super::files::handle_preview))
        .routes(routes!(super::sessions_api::handle_session_step))
        .routes(routes!(
            super::sessions_api::handle_list_scheduled,
            super::sessions_api::handle_create_scheduled
        ))
        .routes(routes!(super::sessions_api::handle_cancel_scheduled))
        .routes(routes!(super::sessions_api::handle_edit_scheduled))
        .routes(routes!(super::sessions_api::handle_list_cron_tasks))
        .routes(routes!(super::sessions_api::handle_list_all_cron_tasks))
        .routes(routes!(super::sessions_api::handle_create_cron_task))
        .routes(routes!(
            super::sessions_api::handle_create_project_cron_task
        ))
        .routes(routes!(
            super::sessions_api::handle_update_project_cron_task
        ))
        .routes(routes!(
            super::sessions_api::handle_delete_project_cron_task
        ))
        .routes(routes!(super::sessions_api::handle_update_cron_task))
        .routes(routes!(super::sessions_api::handle_delete_cron_task))
        .routes(routes!(super::sessions_api::handle_cron_preview))
        .routes(routes!(super::sessions_api::handle_session_events))
        .routes(routes!(super::sessions_api::handle_session_model))
        .routes(routes!(super::sessions_api::handle_session_effort))
        .routes(routes!(super::sessions_api::handle_session_vendor))
        // Read-only public chat share: GET/POST/DELETE the session's share
        // (the public reading page itself is `/share/{id}`, outside auth).
        .routes(routes!(
            super::share::handle_get_session_share,
            super::share::handle_post_session_share,
            super::share::handle_delete_session_share
        ))
        .routes(routes!(super::share::handle_list_shares))
        // v0.8.19 — interrupt the running turn WITHOUT destroying the session
        // (keeps context for a /model switch).
        .routes(routes!(super::sessions_api::handle_session_interrupt))
        // v0.8.21 — history list, resume stopped session.
        .routes(routes!(super::sessions_api::handle_session_history_list))
        .routes(routes!(super::sessions_api::handle_session_resume))
        // Unified rail poll: every visible project's live + history rows in one
        // request, ETag/304 cached.
        .routes(routes!(super::sessions_api::handle_rail))
        // Settings → 控制台: admin/operator chat-style bash console.
        .routes(routes!(super::console::handle_console))
        .routes(routes!(super::console::handle_console_events))
        .routes(routes!(super::console::handle_console_exec))
        .routes(routes!(super::console::handle_console_clear))
        .routes(routes!(super::console::handle_console_interrupt))
        // Settings → 控制台 files (rooted at the console's current cwd).
        .routes(routes!(super::console::handle_console_files))
        .routes(routes!(super::console::handle_console_file))
        .routes(routes!(super::console::handle_console_mint_preview))
        .routes(routes!(super::console::handle_console_preview))
        .routes(routes!(super::console::handle_console_file_download))
        .routes(routes!(super::console::handle_console_file_upload))
        // Global SSE feed used by the session rail's lifecycle refresher.
        .routes(routes!(super::agents::handle_agents_events))
}

/// The complete `/api/v1` router PLUS its self-documenting endpoints.
///
/// Returns a `Router<AppState>` carrying every `/api/v1` handler (the
/// live surface), the spec at [`OPENAPI_JSON_PATH`], and the Scalar UI at
/// [`DOCS_PATH`]. [`super::stateful_router`] merges this in place of the
/// seven former per-module `.merge(...)` calls, so the auth layer wraps it
/// all uniformly.
pub fn api_v1_router() -> axum::Router<AppState> {
    let (router, api) = build_api_v1().split_for_parts();
    router
        // v0.9.0 reverse-connection — WS endpoints (not OpenAPI-documented;
        // the shared auth layer still wraps them: agent-token bearer →
        // identity `host:<id>`).
        .route(
            "/api/v1/hosts/channel",
            axum::routing::get(super::hosts::handle_host_channel),
        )
        .route(
            "/api/v1/hosts/exec/{nonce}",
            axum::routing::get(super::hosts::handle_host_exec_dialback),
        )
        .route(OPENAPI_JSON_PATH, axum::routing::get(serve_openapi_json))
        // v0.8.7 review-fix (R-M5) — serve the SELF-HOSTED Scalar UI: a custom
        // HTML page whose loader `<script src>` points at the vendored JS route
        // below, NOT `cdn.jsdelivr.net`. Works offline / air-gapped.
        .route(SCALAR_JS_PATH, axum::routing::get(serve_scalar_js))
        .merge(Scalar::with_url(DOCS_PATH, api.clone()).custom_html(scalar_docs_html()))
        // Stash the generated spec in an extension-free closure capture so
        // the JSON handler can serve it without rebuilding. `Scalar` already
        // owns a clone for the UI; we keep our own for the raw-JSON route.
        .layer(axum::Extension(SpecHandle(std::sync::Arc::new(api))))
}

/// The generated spec, cloned once at router-build time and shared (cheap
/// `Arc`) with the `/api/v1/openapi.json` handler. Wrapped in a newtype so
/// the axum `Extension` extractor can find it unambiguously.
#[derive(Clone)]
struct SpecHandle(std::sync::Arc<utoipa::openapi::OpenApi>);

/// `GET /api/v1/openapi.json` — serve the generated OpenAPI 3.x document.
async fn serve_openapi_json(
    axum::Extension(spec): axum::Extension<SpecHandle>,
) -> impl IntoResponse {
    axum::Json((*spec.0).clone())
}

/// Test/debug seam: the generated spec on its own (no axum wiring). Used
/// by the route↔spec drift test to assert the operation set without
/// spinning a server.
pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    build_api_v1().split_for_parts().1
}
