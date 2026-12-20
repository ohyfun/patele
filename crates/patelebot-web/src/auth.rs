//! Auth middleware for the patelebot web layer.
//!
//! ## Decision: whole-app gate (default deny)
//!
//! When [`AuthState::enabled`] is true, every resource route requires either
//! an account session cookie (`patelebot_session`, from
//! `POST /api/v1/auth/login`) or an API token (`Authorization: Bearer
//! patelebot:<hex>`). The ONLY anonymous surfaces are:
//!
//! - `GET /share/{id}` + `GET /share/{id}/media/{name}` — published chats
//!   (mounted outside this layer by `routes::share::public_router`);
//! - `POST /api/v1/auth/login` — the credential exchange;
//! - the static SPA/PWA shell (`/`, `/app/*`, `/assets/spa/*`, root PWA
//!   files) so the login form can render;
//! - `GET /health` — a bare `{status:"ok"}` liveness probe; the detailed
//!   daemon identity is returned only to authenticated callers;
//! - `POST /mcp` — self-gated with its own session/enrollment bearer (never
//!   cookies, never anonymous);
//! - sandboxed preview SUBRESOURCES inside a preview document the user
//!   already opened; the preview document itself requires login.
//!
//! ## CSRF defense (SameSite=Strict cookie)
//!
//! CSRF is defeated by the `SameSite=Strict` attribute on the
//! `patelebot_token` cookie (set in [`auth_layer`]). Under `Strict` the
//! browser refuses to attach the cookie to **any** cross-site request —
//! including mutating POST/PUT/DELETE form-submits *and* top-level
//! navigations — so a malicious page on attacker.example cannot ride
//! the victim's cookie. The other auth path is the `Authorization:
//! Bearer patelebot:<hex>` header, which a cross-origin page cannot forge
//! (it is not in the CORS "simple header" allowlist, and a custom
//! header triggers a preflight we never permit). Either way the
//! attacker can produce neither a valid cookie nor a valid header
//! against `/api/<slug>/...`, so no authenticated mutating request is
//! possible.
//!
//! Note: the middleware does **not** require the `Authorization` header
//! on mutating methods. A same-origin request authenticated by the
//! cookie alone is accepted for every method — `SameSite=Strict` (not
//! per-method header enforcement) is what carries the CSRF guarantee.
//! This keeps the cookie carry-over flow (step 3 below) working for the
//! same-origin SPA without forcing it to echo the bearer token.
//!
//! Same-origin clients: the SPA stores the token and injects it via
//! `Authorization: Bearer` on every fetch (see
//! `web/src/lib/fetchInterceptor.ts`); the cookie is the fallback for
//! plain navigations / SSE that cannot set a header.
//!
//! Architecture refs: `docs/versions/v0-3/prd.md` §6.2.4 / §6.2.5 / §9.

use std::net::SocketAddr;
use std::path::Path;

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use axum_extra::extract::{
    cookie::{Cookie, SameSite},
    CookieJar,
};
use serde_json::json;
use subtle::ConstantTimeEq;

use patelebot_core::session_secret;
use patelebot_core::tenants::TenantRegistry;

use crate::state::AppState;

/// Wire-format token prefix. Tokens are written + checked as
/// `patelebot:<hex>` so a leaked token is grep-able by purpose.
pub const TOKEN_PREFIX: &str = "patelebot:";

/// Cookie name set by the URL shim. HttpOnly + SameSite=Strict.
pub const COOKIE_NAME: &str = "patelebot_token";

/// How long a freshly-minted session cookie lives, in days.
/// Set as `Max-Age` so the cookie is **persistent** (written to disk →
/// survives a browser restart) yet self-expiring.
///
/// Steady-state: a valid cookie short-circuits before Bearer re-mint, so the
/// clock does **not** slide on every request — at rest the user is forced to
/// re-login after this many days. Caveat (accepted, 2026-07-29 review): if the
/// cookie dies first while the SPA localStorage Bearer is still valid, the
/// next Bearer REST call re-mints a **new** full Max-Age window, so the
/// effective continuous login can stretch toward ~2× this window until both
/// paths finally expire. That is a heal of the dual-auth desync, not a
/// sliding session. Do not "fix" by re-minting on the valid-cookie path —
/// that would turn this into a true sliding window.
pub const COOKIE_MAX_AGE_DAYS: i64 = 7;

/// Query-string parameter parsed by the URL shim.
pub const QUERY_PARAM: &str = "token";

/// Auth state attached to [`AppState`].
///
/// v0.8.24 — the admin token lives behind a shared `Arc<RwLock<…>>` so the
/// self-serve reset (`POST /api/v1/me/reset-token`) can rotate it LIVE:
/// every `AppState` clone (one per request) shares the same cell, so the
/// new token is accepted immediately, without a daemon restart.
#[derive(Debug, Clone)]
pub struct AuthState {
    /// If false, the middleware passes every request through (the
    /// loopback default + explicit `--no-auth`).
    pub enabled: bool,
    /// Hex-encoded ADMIN API token (no `patelebot:` prefix). Kept for the
    /// CLI/scripts and the pre-accounts links: a browser logs in with a
    /// password and gets a session cookie instead.
    token: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// Browser logins. Shared by every `AppState` clone (one per request);
    /// persisted under `secrets/sessions.json` so a daemon restart does not
    /// sign every tab out.
    pub sessions: std::sync::Arc<crate::accounts::SessionStore>,
    /// Failed-login throttle (per username + client).
    pub limiter: std::sync::Arc<crate::accounts::LoginLimiter>,
}

impl AuthState {
    /// Auth-off (loopback default / `--no-auth` opt-out).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            token: std::sync::Arc::new(std::sync::RwLock::new(None)),
            sessions: std::sync::Arc::new(crate::accounts::SessionStore::in_memory()),
            limiter: std::sync::Arc::new(crate::accounts::LoginLimiter::default()),
        }
    }

    /// Auth-on with the supplied admin API token (sessions in memory only —
    /// for tests and embedded servers).
    pub fn enabled(token: String) -> Self {
        Self {
            enabled: true,
            token: std::sync::Arc::new(std::sync::RwLock::new(Some(token))),
            sessions: std::sync::Arc::new(crate::accounts::SessionStore::in_memory()),
            limiter: std::sync::Arc::new(crate::accounts::LoginLimiter::default()),
        }
    }

    /// Auth-on with the admin API token AND a persisted session store.
    pub fn enabled_at(token: String, sessions_path: std::path::PathBuf) -> Self {
        Self {
            enabled: true,
            token: std::sync::Arc::new(std::sync::RwLock::new(Some(token))),
            sessions: std::sync::Arc::new(crate::accounts::SessionStore::load(sessions_path)),
            limiter: std::sync::Arc::new(crate::accounts::LoginLimiter::default()),
        }
    }

    /// The current bare-hex admin token; `None` when disabled.
    pub fn current_token(&self) -> Option<String> {
        self.token.read().ok().and_then(|t| t.clone())
    }

    /// Rotate the in-memory admin token (the caller has already persisted the
    /// new value). Takes effect for the NEXT request on every AppState clone.
    pub fn rotate(&self, new_hex: String) {
        if let Ok(mut guard) = self.token.write() {
            *guard = Some(new_hex);
        }
    }

    /// Wire-format token (`patelebot:<hex>`) for templates / docs. Returns
    /// `None` when auth is disabled.
    pub fn wire_token(&self) -> Option<String> {
        self.current_token().map(|t| format!("{TOKEN_PREFIX}{t}"))
    }
}

/// The ACCOUNT ROW behind an authenticated request (session or API token).
///
/// Distinct from [`Identity`] on purpose: an admin account's identity is
/// `admin` (the owner tag every existing project was created under), while
/// account-level endpoints (password, API token) must address the row itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedAccount(pub String);

/// v0.8.18 档1 — the resolved identity of an authenticated request, injected
/// into the request extensions by [`auth_layer`] so handlers can scope to the
/// caller. The bootstrap (owner) web token from `patelebot config` resolves to
/// `admin`; per-user tokens from the tenant registry resolve to that tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// `"admin"` for the bootstrap token (the owner), else the tenant id.
    pub id: String,
    /// Whether this is the admin/owner (manages users; sees everything).
    pub is_admin: bool,
}

impl Identity {
    /// The owner / bootstrap-token identity (full access, manages users).
    pub fn admin() -> Self {
        Self {
            id: "admin".to_string(),
            is_admin: true,
        }
    }

    /// A per-user tenant identity.
    pub fn tenant(id: String) -> Self {
        Self {
            id,
            is_admin: false,
        }
    }

    /// This identity's owner tag for resources it creates on the web
    /// (a project's `ProjectState.owner` / a session owner, `"channel:chat_id"`).
    /// The `user:` namespace is the SYNTHETIC identity channel (NOT a delivery
    /// channel — see the gateway's `canonical_owner`): the admin uses the shared
    /// `user:web-api` pool; a per-user tenant owns `user:<id>`.
    pub fn owner_tag(&self) -> String {
        patelebot_core::identity::owner_tag(&self.id, self.is_admin)
    }

    /// v0.8.20 — the bare chat_id of this identity's WEB FRONTEND (the delivery
    /// channel `"web"`): `"web-api"` for the admin, else the tenant id. Threaded
    /// into the gateway's web session creation as the `reply_to` seed; the gateway
    /// then derives the OWNER as `user:<id>` via `canonical_owner` (web↔IM
    /// convergence — the tenant's own IM bot then sees it too).
    pub fn web_chat_id(&self) -> String {
        patelebot_core::identity::web_chat_id(&self.id, self.is_admin)
    }

    /// Whether this identity may see a resource owned by `owner` (a project's
    /// `ProjectState.owner` or a session owner). Own resources are always
    /// visible (the admin's `user:web-api` pool, or a tenant's `user:<id>`). The
    /// admin/operator additionally sees every NON-tenant resource — unowned
    /// (legacy CLI projects, `None`) and IM-owned (`telegram:*`) — but NOT a
    /// per-user tenant's resources (`user:<id>`), which stay private to that
    /// tenant (档1 owner ruling: admin does not peek into tenants' projects). A
    /// tenant sees ONLY its own.
    pub fn can_see_owner(&self, owner: Option<&str>) -> bool {
        patelebot_core::identity::can_see_owner(&self.id, self.is_admin, owner)
    }
}

/// `Some(403)` unless the caller is the admin/owner — the shared gate for every
/// admin-only route (user management and global IM credentials).
pub fn deny_non_admin(identity: &Identity) -> Option<Response> {
    if identity.is_admin {
        None
    } else {
        Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "admin only: this surface is owner-gated"})),
            )
                .into_response(),
        )
    }
}

/// v0.8.18 档1 — the caller's OWN presented wire token (`patelebot:<hex>`), stashed
/// by [`auth_layer`] so `GET /api/v1/auth/token` returns the CALLER's token, not
/// the admin's (a tenant must never receive the bootstrap token = escalation).
/// Absent on the no-auth/loopback path → the endpoint reports auth-not-required.
#[derive(Debug, Clone)]
pub struct PresentedToken(pub String);

/// v0.8.18 档1 — the project-ownership gate for **every** `/api/v1/projects/
/// {slug}/...` route (the single choke point: no project-scoped route can leak,
/// and new ones are covered automatically — vs. gating each handler). Runs
/// AFTER [`auth_layer`] (so [`Identity`] is in the request extensions). If the
/// caller can't see the addressed project, 404 before the handler runs. The
/// bare `/api/v1/projects` collection (list/create) has no slug → not gated
/// here (the list is filtered per-identity in `build_projects`).
pub async fn project_acl_layer(State(app): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(slug) = project_slug_from_path(req.uri().path()) {
        // Fail closed: this layer sits INSIDE `auth_layer`, so a request
        // without an authenticated identity must never inherit an admin
        // fallback (a future route mounted outside the gate would otherwise
        // become an ownership bypass).
        let Some(identity) = req.extensions().get::<Identity>().cloned() else {
            return (StatusCode::UNAUTHORIZED, "auth required").into_response();
        };
        if !crate::routes::api_v1::can_see_project(&app, &identity, slug) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("project not found: {slug}")})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Extract the addressed project `{slug}` from ANY project-scoped path, so the
/// one middleware covers every route family that names a project:
///
/// - `/api/v1/projects/{slug}[/...]` — the REST resource tree,
/// - `/api/{slug}/...` — the legacy per-project action routes (`btw`, `pause`,
///   `resume`, `inject_decision`) and the pane snapshots,
/// - `/ws/{slug}/pty`, `/ws/{slug}/{sid}/pty` — the live terminal sockets.
///
/// Cross-user fix (2026-07-28) — the last two families used to sit OUTSIDE the choke point with no
/// identity check at all, so any authenticated tenant could snapshot or attach
/// a PTY to another user's project (and POST its pause/resume/btw actions).
/// `None` for the bare collection path (`/api/v1/projects`) and for the
/// non-project routes that share those prefixes (`/api/v1/...`, `/api/docs`,
/// `/ws/chat`).
fn project_slug_from_path(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix("/api/v1/projects/") {
        // Collection action: creates a new catalog entry and stamps the caller
        // as owner, so it has the same ACL posture as POST /projects (there is
        // no existing project slug to authorize yet).
        if rest == "import" {
            return None;
        }
        return non_empty(first_segment(rest));
    }
    if let Some(rest) = path.strip_prefix("/api/") {
        let head = first_segment(rest);
        // `/api/v1/...` is the versioned tree (handled above); `/api/docs...`
        // is the Scalar UI. Neither names a project.
        if head == "v1" || head == "docs" {
            return None;
        }
        return non_empty(head);
    }
    if let Some(rest) = path.strip_prefix("/ws/") {
        let head = first_segment(rest);
        // `/ws/chat` is the browser chat socket — identity-scoped, not project-
        // scoped (it binds to the caller's own identity, see `chat_ws`).
        if head == "chat" {
            return None;
        }
        return non_empty(head);
    }
    None
}

fn first_segment(rest: &str) -> &str {
    rest.split('/').next().unwrap_or(rest)
}

fn non_empty(slug: &str) -> Option<&str> {
    (!slug.is_empty()).then_some(slug)
}

/// Strip the `patelebot:` wire prefix from a presented token → the bare hex (the
/// value compared / stored in the cookie). `None` when the prefix is absent.
fn bare_hex(presented: &str) -> Option<&str> {
    presented.strip_prefix(TOKEN_PREFIX)
}

/// Resolve a bare-hex token to an [`Identity`]: the admin token (the bootstrap
/// web token) → admin; else a per-user tenant token from the registry → that
/// tenant; else `None`. Constant-time compares throughout.
pub fn resolve_identity(bare: &str, admin_hex: &str, tenants_path: &Path) -> Option<Identity> {
    if session_secret::ct_eq(bare, admin_hex) {
        return Some(Identity::admin());
    }
    // A user's personal API token. The account's ROLE decides what it may do:
    // an admin account's token is the instance owner, a member's is a tenant.
    TenantRegistry::load(tenants_path)
        .by_token(bare)
        .map(crate::accounts::identity_of)
}

/// Resolve a web request's cookie/Bearer credentials without the SPA login
/// query shim and without public-shell bypasses. Used by the DSH companion
/// port, whose entire surface is a reverse proxy into a local DSH process and
/// must therefore fail closed on anonymous requests.
pub fn resolve_strict_web_identity(
    auth: &AuthState,
    patelebot_root: &Path,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<Option<Identity>, &'static str> {
    if !auth.enabled {
        return Ok(Some(Identity::admin()));
    }
    let tenants = patelebot_root.join("secrets").join("users");
    // 1. The browser's login.
    if let Some(raw) = session_cookie(jar) {
        if let Some(session) = auth.sessions.resolve(raw) {
            if let Some(tenant) = TenantRegistry::load(&tenants).by_id(&session.user_id) {
                return Ok(Some(crate::accounts::identity_of(tenant)));
            }
        }
    }
    // 2. A script's personal API token (or the admin one).
    if let Some(h) = headers.get(header::AUTHORIZATION) {
        if let Some(presented) = parse_bearer(h) {
            if let Some(bare) = bare_hex(presented) {
                if let Some(expected) = auth.current_token() {
                    if let Some(id) = resolve_identity(bare, &expected, &tenants) {
                        return Ok(Some(id));
                    }
                } else if let Some(id) = TenantRegistry::load(&tenants)
                    .by_token(bare)
                    .map(crate::accounts::identity_of)
                {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}

/// v0.8.24 Track D — resolve a join-token or satellite agent-token to a
/// non-admin identity. Join tokens map to `host-join` (only useful for
/// `POST /hosts/join`); agent tokens map to `host:<id>` (heartbeat).
pub fn resolve_host_token(bare: &str, patelebot_root: &Path) -> Option<Identity> {
    use patelebot_core::host_registry::{
        join_tokens_path_in, registry_path_in, HostRegistry, JoinTokenStore,
    };
    let tok_path = join_tokens_path_in(patelebot_root);
    if let Ok(store) = JoinTokenStore::load(&tok_path) {
        if store.contains_valid(bare) {
            return Some(Identity {
                id: "host-join".to_string(),
                is_admin: false,
            });
        }
    }
    let reg_path = registry_path_in(patelebot_root);
    if let Ok(reg) = HostRegistry::load(&reg_path) {
        if let Some(h) = reg.by_agent_token(bare) {
            return Some(Identity {
                id: format!("host:{}", h.id),
                is_admin: false,
            });
        }
    }
    None
}

/// Decide whether a `SocketAddr` is loopback (auth defaults off) or
/// non-loopback (auth defaults on).
pub fn is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Constant-time check that `presented` (full `patelebot:<hex>` string)
/// matches the configured token. The `subtle::ConstantTimeEq` impl on
/// byte slices already short-circuits on differing lengths in a way
/// that doesn't leak content; the upstream contract is that *content*
/// timing must not vary, which is what we need to defeat the
/// LAN-attacker threat model in PRD §9.1.
pub fn validate_bearer(presented: &str, expected_hex: &str) -> bool {
    let prefix = TOKEN_PREFIX.as_bytes();
    let bytes = presented.as_bytes();
    if bytes.len() != prefix.len() + expected_hex.len() {
        return false;
    }
    if !bytes.starts_with(prefix) {
        return false;
    }
    let hex = &bytes[prefix.len()..];
    hex.ct_eq(expected_hex.as_bytes()).into()
}

/// Extract the bearer token from `Authorization: Bearer patelebot:<hex>`,
/// returning the full `patelebot:<hex>` slice (post-`Bearer ` chomp).
fn parse_bearer(value: &HeaderValue) -> Option<&str> {
    let s = value.to_str().ok()?;
    let rest = s.strip_prefix("Bearer ")?;
    Some(rest.trim())
}

/// The middleware itself, plumbed via `from_fn_with_state`.
///
/// Order of checks (v0.8.20 — cookie BEFORE header, the ownership-leak fix):
///
/// 1. If `auth.enabled = false` → pass through (loopback = owner = admin).
/// 2. Query string `?token=` present + valid → set HttpOnly cookie + 302
///    redirect to URI minus the `token` parameter (an explicit login link
///    always wins — it (re)establishes the cookie).
/// 3. Cookie value valid → pass through (the CURRENT login; checked before the
///    Authorization header so a stale `Bearer` the SPA fetch shim still injects
///    can't shadow a freshly-set tenant cookie).
/// 4. Bearer header valid → pass through + **re-mint the session cookie** when
///    the request reached this branch (cookie missing/invalid). Cookieless
///    clients (curl, iOS-PWA localStorage Bearer) keep working; after one
///    successful REST call the cookie is restored for EventSource / WS.
/// 5. Else → 401 plain-text "auth required".
pub async fn auth_layer(
    State(app): State<AppState>,
    jar: CookieJar,
    mut req: Request,
    next: Next,
) -> Response {
    let auth = app.auth.clone();
    if !auth.enabled {
        // Loopback / --no-auth: the local operator IS the owner → admin identity.
        req.extensions_mut().insert(Identity::admin());
        return next.run(req).await;
    }
    // The login call IS the credential exchange — it cannot require one. Every
    // other auth endpoint works on the session it returns.
    if req.uri().path() == "/api/v1/auth/login" {
        return next.run(req).await;
    }
    let tenants = app.paths.users_dir();

    // 1. The browser's LOGIN — an opaque session cookie. This is what a person
    //    gets after POST /api/v1/auth/login; it is checked before the bearer
    //    branch so a stale API token in an old client cannot shadow the tab.
    if let Some(raw) = session_cookie(&jar).map(str::to_string) {
        if let Some(session) = auth.sessions.resolve(&raw) {
            let registry = TenantRegistry::load(&tenants);
            let Some(tenant) = registry.by_id(&session.user_id) else {
                // The account was deleted while this tab was open.
                auth.sessions.destroy(&raw);
                return (StatusCode::UNAUTHORIZED, "auth required").into_response();
            };
            // A forced first-login change only leaves the account routes open.
            if tenant.must_change_password && !is_password_change_allowed(req.uri().path()) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({
                        "error": "password change required",
                        "code": "PASSWORD_CHANGE_REQUIRED",
                    })),
                )
                    .into_response();
            }
            // CSRF: SameSite=Strict already keeps the cookie off cross-site
            // requests; this is the second lock — a state-changing call that
            // NAMES a foreign origin is refused even if a browser quirk lets the
            // cookie through.
            if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
                && !same_origin(&req)
            {
                return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
            }
            req.extensions_mut()
                .insert(AuthenticatedAccount(tenant.id.clone()));
            req.extensions_mut()
                .insert(crate::accounts::identity_of(tenant));
            return next.run(req).await;
        }
    }

    // 2. A script's API token — `Authorization: Bearer patelebot:<hex>`.
    //    Per-user tokens resolve to that account (role decides admin vs
    //    tenant); the admin token file still works for the CLI.
    if let Some(h) = req.headers().get(header::AUTHORIZATION) {
        if let Some(presented) = parse_bearer(h) {
            if let Some(bare) = bare_hex(presented) {
                let bare = bare.to_string();
                let presented = presented.to_string();
                let registry = TenantRegistry::load(&tenants);
                let account_row = registry.by_token(&bare).map(|t| t.id.clone());
                let api_identity = auth
                    .current_token()
                    .and_then(|expected| resolve_identity(&bare, &expected, &tenants))
                    .or_else(|| registry.by_token(&bare).map(crate::accounts::identity_of));
                if let Some(id) = api_identity {
                    // The admin token file has no row of its own: point at the
                    // admin ACCOUNT so account endpoints still address one.
                    let row = account_row.or_else(|| {
                        id.is_admin
                            .then(|| {
                                registry
                                    .list()
                                    .iter()
                                    .find(|t| t.role == patelebot_core::tenants::UserRole::Admin)
                                    .map(|t| t.id.clone())
                            })
                            .flatten()
                    });
                    if let Some(row) = row {
                        req.extensions_mut().insert(AuthenticatedAccount(row));
                    }
                    req.extensions_mut().insert(id);
                    req.extensions_mut().insert(PresentedToken(presented));
                    return next.run(req).await;
                }
                // v0.8.24 Track D — join-token / satellite agent-token may
                // authenticate only the host-join + heartbeat surfaces (not
                // admin). Identity is NOT admin so deny_non_admin still gates
                // list/mint/register-mcp.
                if let Some(id) = resolve_host_token(&bare, &app.paths.root) {
                    req.extensions_mut().insert(id);
                    req.extensions_mut().insert(PresentedToken(presented));
                    return next.run(req).await;
                }
            }
        }
    }

    // 3. Sandboxed file-preview SUBRESOURCES only. The preview document is an
    //    opaque-origin iframe (no `allow-same-origin`), so its relative
    //    script/style/image requests do not carry the SameSite session cookie.
    //    A preview URL therefore opens ONLY after a normal login on the
    //    document; assets inside that document may present the preview ticket
    //    itself — never a top-level navigation (a pasted preview URL is a
    //    401, not a public resource). The handler additionally checks that
    //    the ticket was minted by the authenticated caller.
    if (req.method() == Method::GET || req.method() == Method::HEAD)
        && preview_subresource_request(&req)
    {
        if let Some((slug, ticket)) =
            crate::routes::files::preview_ticket_path(req.method(), req.uri().path())
        {
            if let Some(identity) = app.file_previews.principal(&slug, &ticket) {
                req.extensions_mut().insert(identity);
                return next.run(req).await;
            }
        }
    }

    // 4. Unauthenticated request for the SPA shell (index.html + hashed bundle
    //    + the `/` → `/app/` redirect): SERVE it instead of 401, so the login
    //    form can render. Every `/api/*` route stays gated. GET-only.
    if req.method() == Method::GET && is_public_shell_path(req.uri().path()) {
        return next.run(req).await;
    }

    // 5. Liveness probe: anonymous callers only learn that the daemon is up.
    //    The detailed identity (home, pid, build, bind) requires a login; the
    //    handler checks whether an Identity extension is present.
    if req.method() == Method::GET && req.uri().path() == "/health" {
        return next.run(req).await;
    }

    (StatusCode::UNAUTHORIZED, "auth required").into_response()
}

/// The session cookie for a freshly minted login. HttpOnly (no JS read),
/// SameSite=Strict (no cross-site send), Path=/, 7-day Max-Age.
pub fn session_cookie_value(raw: &str) -> Cookie<'static> {
    Cookie::build((crate::accounts::SESSION_COOKIE, raw.to_string()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path("/")
        .max_age(cookie::time::Duration::days(COOKIE_MAX_AGE_DAYS))
        .build()
}

/// The cookie that LOGS OUT (empty value, expires immediately).
pub fn cleared_session_cookie() -> Cookie<'static> {
    Cookie::build((crate::accounts::SESSION_COOKIE, String::new()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path("/")
        .max_age(cookie::time::Duration::seconds(0))
        .build()
}

/// The raw login token from the cookie jar (a *session* token, not an API token).
pub fn session_cookie(jar: &CookieJar) -> Option<&str> {
    jar.get(crate::accounts::SESSION_COOKIE)
        .map(|c| c.value())
        .filter(|value| !value.is_empty())
}

/// While a password change is pending, only the account endpoints are open —
/// the console must be reachable far enough to change the password, and nothing
/// else.
fn is_password_change_allowed(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/auth/me" | "/api/v1/auth/password" | "/api/v1/auth/logout" | "/health"
    ) || is_public_shell_path(path)
}

/// Whether a state-changing request names THIS origin (or names none). Browsers
/// always send `Origin` on cross-origin POSTs; same-origin fetches from the SPA
/// send it too, so a mismatch is a real cross-site attempt.
fn same_origin(req: &Request) -> bool {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let Some(host) = host else {
        // No Host header (HTTP/1.0 clients, unix sockets): nothing to compare.
        return true;
    };
    for name in [header::ORIGIN, header::REFERER] {
        let Some(value) = req.headers().get(name).and_then(|v| v.to_str().ok()) else {
            continue;
        };
        let authority = value
            .split("://")
            .nth(1)
            .unwrap_or(value)
            .split('/')
            .next()
            .unwrap_or("");
        if !authority.is_empty() && authority != host {
            return false;
        }
    }
    true
}

/// Paths that make up the public SPA shell — the SPA `index.html` (any
/// `/app` route, resolved client-side by react-router), the vite hashed bundle
/// (`/assets/spa/...`), and the bare-domain `/` → `/app/` redirect. These are
/// served to unauthenticated visitors (see [`auth_layer`] step 5) so the
/// in-browser token flow can run; they hold no project state or secrets. Every
/// other path — notably all of `/api/...` — stays behind the token gate.
/// Whether a request carries the Fetch Metadata a browser attaches to an
/// embedded subresource (script/style/image/font/…) or to a navigation that
/// originates inside the opaque sandboxed preview iframe. Missing metadata
/// (curl, direct address-bar navigation) is never a preview subresource.
fn preview_subresource_request(req: &Request) -> bool {
    let header_value = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase)
    };
    let Some(dest) = header_value("sec-fetch-dest") else {
        return false;
    };
    // Only a sandboxed iframe's opaque origin is cross-site. A same-origin
    // page (or a normal navigation) must use the real session cookie, so a
    // leaked ticket cannot turn an authenticated surface into a public one.
    if header_value("sec-fetch-site").as_deref() != Some("cross-site") {
        return false;
    }
    !matches!(
        dest.as_str(),
        "" | "document" | "empty" | "embed" | "object"
    )
}

fn is_public_shell_path(path: &str) -> bool {
    path == "/"
        || path == "/app"
        || path.starts_with("/app/")
        || path.starts_with("/assets/spa/")
        // The PWA manifest + icons: the BROWSER fetches these, anonymously
        // (a manifest request carries no cookie and no Bearer), so gating them
        // means a phone can never install the app. They carry no secrets —
        // the same content the public shell already serves under `/app/`.
        || crate::routes::assets::is_root_pwa_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_bearer_accepts_correct_token() {
        assert!(validate_bearer("patelebot:deadbeef", "deadbeef"));
    }

    #[test]
    fn validate_bearer_rejects_wrong_hex() {
        assert!(!validate_bearer("patelebot:deadbeef", "deadbeee"));
    }

    #[test]
    fn validate_bearer_rejects_missing_prefix() {
        assert!(!validate_bearer("Bearer deadbeef", "deadbeef"));
        assert!(!validate_bearer("deadbeef", "deadbeef"));
    }

    #[test]
    fn validate_bearer_rejects_length_mismatch() {
        assert!(!validate_bearer("patelebot:dead", "deadbeef"));
        assert!(!validate_bearer("patelebot:deadbeefdeadbeef", "deadbeef"));
    }

    #[test]
    fn auth_state_wire_token_round_trip() {
        let s = AuthState::enabled("abc123".into());
        assert_eq!(s.wire_token().unwrap(), "patelebot:abc123");
        let off = AuthState::disabled();
        assert!(off.wire_token().is_none());
    }

    #[test]
    fn parse_bearer_strips_prefix() {
        let h = HeaderValue::from_static("Bearer patelebot:abc");
        assert_eq!(parse_bearer(&h), Some("patelebot:abc"));
        let h2 = HeaderValue::from_static("Basic patelebot:abc");
        assert_eq!(parse_bearer(&h2), None);
    }

    #[test]
    fn is_loopback_recognizes_127_and_v6() {
        let v4: SocketAddr = "127.0.0.1:7331".parse().unwrap();
        assert!(is_loopback(&v4));
        let v6: SocketAddr = "[::1]:7331".parse().unwrap();
        assert!(is_loopback(&v6));
        let lan: SocketAddr = "192.168.1.5:7331".parse().unwrap();
        assert!(!is_loopback(&lan));
        let any: SocketAddr = "0.0.0.0:7331".parse().unwrap();
        assert!(!is_loopback(&any));
    }

    #[test]
    fn is_public_shell_path_covers_spa_shell_but_never_the_api() {
        // SPA shell + redirect root are public.
        assert!(is_public_shell_path("/"));
        assert!(is_public_shell_path("/app"));
        assert!(is_public_shell_path("/app/"));
        assert!(is_public_shell_path("/app/chat/s/s1"));
        assert!(is_public_shell_path("/assets/spa/index-abc123.js"));
        // PWA install files are fetched anonymously by the browser.
        assert!(is_public_shell_path("/manifest.json"));
        assert!(is_public_shell_path("/icon-192.png"));
        assert!(is_public_shell_path("/sw.js"));
        // The API and every other gated surface are NOT.
        assert!(!is_public_shell_path("/api/v1/auth/token"));
        assert!(!is_public_shell_path("/api/v1/projects/demo/sessions"));
        assert!(!is_public_shell_path("/health"));
        // No prefix-confusion: a path that merely starts with "/app" but is not
        // under the shell must not slip through.
        assert!(!is_public_shell_path("/apple"));
    }

    /// Cross-user fix (2026-07-28) — the ACL choke point must recognise EVERY project-addressed
    /// route family. The regression it guards: `/api/{slug}/…` (actions +
    /// pane snapshots) and `/ws/{slug}/…` (PTY) named a project but were not
    /// matched here, so they ran with no ownership check at all — a tenant
    /// could snapshot or attach a terminal to another user's project.
    #[test]
    fn project_slug_from_path_covers_every_project_addressed_family() {
        // REST resource tree.
        assert_eq!(
            project_slug_from_path("/api/v1/projects/demo"),
            Some("demo")
        );
        assert_eq!(
            project_slug_from_path("/api/v1/projects/demo/sessions"),
            Some("demo")
        );
        // Legacy per-project actions + pane snapshots.
        assert_eq!(project_slug_from_path("/api/demo/pause"), Some("demo"));
        assert_eq!(
            project_slug_from_path("/api/demo/s7/inject_decision"),
            Some("demo")
        );
        assert_eq!(
            project_slug_from_path("/api/demo/pane-snapshot.ansi"),
            Some("demo")
        );
        assert_eq!(
            project_slug_from_path("/api/demo/s7/pane-snapshot.ansi"),
            Some("demo")
        );
        // Live terminal sockets.
        assert_eq!(project_slug_from_path("/ws/demo/pty"), Some("demo"));
        assert_eq!(project_slug_from_path("/ws/demo/s7/pty"), Some("demo"));

        // NOT project-addressed: the collection, the import action, the
        // versioned tree, the docs UI, the identity-scoped chat socket, and
        // anything outside these prefixes.
        assert_eq!(project_slug_from_path("/api/v1/projects"), None);
        assert_eq!(project_slug_from_path("/api/v1/projects/"), None);
        assert_eq!(project_slug_from_path("/api/v1/projects/import"), None);
        assert_eq!(project_slug_from_path("/api/v1/status"), None);
        assert_eq!(project_slug_from_path("/api/v1/sessions/s1/turn"), None);
        assert_eq!(project_slug_from_path("/api/docs"), None);
        assert_eq!(
            project_slug_from_path("/api/docs/scalar-standalone.js"),
            None
        );
        assert_eq!(project_slug_from_path("/ws/chat"), None);
        assert_eq!(project_slug_from_path("/app/chat/s/s1"), None);
        assert_eq!(project_slug_from_path("/health"), None);
    }

    #[test]
    fn bare_hex_strips_only_the_wire_prefix() {
        assert_eq!(bare_hex("patelebot:deadbeef"), Some("deadbeef"));
        assert_eq!(bare_hex("deadbeef"), None);
        assert_eq!(bare_hex("Bearer patelebot:x"), None);
    }

    #[test]
    fn can_see_owner_admin_sees_non_tenant_tenant_sees_own() {
        // 档1 owner ruling: the admin/operator does NOT see a per-user tenant's
        // projects (`user:<id>`), but DOES see its own pool, unowned, + IM-owned.
        let admin = Identity::admin();
        assert_eq!(admin.owner_tag(), "user:web-api");
        assert!(admin.can_see_owner(Some("user:web-api")), "own admin pool");
        assert!(admin.can_see_owner(None), "unowned legacy/CLI project");
        assert!(admin.can_see_owner(Some("telegram:123")), "IM-owned");
        assert!(
            !admin.can_see_owner(Some("user:u1")),
            "a tenant's project is PRIVATE from admin"
        );

        let t = Identity::tenant("u1".to_string());
        assert_eq!(t.owner_tag(), "user:u1");
        assert!(t.can_see_owner(Some("user:u1")), "owns it");
        assert!(!t.can_see_owner(Some("user:u2")), "another tenant's");
        assert!(!t.can_see_owner(None), "legacy/admin-pool project");
        assert!(!t.can_see_owner(Some("telegram:1")), "IM-owned");
        assert!(
            !t.can_see_owner(Some("user:web-api")),
            "the admin pool is not the tenant's"
        );
    }

    #[test]
    fn is_tenant_owned_only_for_per_user_tags() {
        assert!(patelebot_core::identity::is_tenant_owned(Some("user:u1")));
        assert!(patelebot_core::identity::is_tenant_owned(Some(
            "user:abc123"
        )));
        assert!(
            !patelebot_core::identity::is_tenant_owned(Some("user:web-api")),
            "shared admin pool"
        );
        assert!(
            !patelebot_core::identity::is_tenant_owned(Some("telegram:1")),
            "IM-owned"
        );
        assert!(!patelebot_core::identity::is_tenant_owned(None), "unowned");
    }

    #[test]
    fn resolve_identity_admin_tenant_and_unknown() {
        use patelebot_core::tenants::TenantRegistry;
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("users");
        let mut reg = TenantRegistry::default();
        let alice = reg.add("alice");
        reg.save(&path).unwrap();

        // The bootstrap (admin) hex → the admin/owner identity.
        let admin = resolve_identity("adminhex", "adminhex", &path).unwrap();
        assert!(admin.is_admin);
        assert_eq!(admin.id, "admin");
        // A per-user token → that tenant (not admin).
        let t = resolve_identity(&alice.web_token, "adminhex", &path).unwrap();
        assert!(!t.is_admin);
        assert_eq!(t.id, alice.id);
        // Neither → None.
        assert!(resolve_identity("nope", "adminhex", &path).is_none());
    }
}
