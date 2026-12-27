//! v0.8.6 W5b ResDisk — project resource lifecycle endpoints.
//!
//! This module owns the **mutating** project resource verbs:
//!
//! - `POST   /api/v1/projects`        → create (bootstrap + register) → 201
//! - `DELETE /api/v1/projects/{slug}` → deregister + stop its sessions → 200
//!
//! The **read** verbs (`GET /api/v1/projects` list, `GET
//! /api/v1/projects/{slug}` detail) are served by the pre-existing
//! [`super::api_v1`] handlers (`handle_projects` → `DashboardRow[]` via
//! `patele_core::collect_projects`; `handle_project` → `ProjectSummary`).
//! axum merges this router's `POST` / `DELETE` method handlers onto the
//! same paths as api_v1's `GET`s — different HTTP methods on one path do
//! not collide. We deliberately do **not** re-register the GETs here: the
//! SPA already consumes api_v1's richer shapes, and a second GET handler
//! on the same path would panic at router build time.
//!
//! **DELETE semantics (locked W5b decision)**: deregister only —
//! `config::remove_project(slug)` plus, when a gateway is attached, stop
//! every live session for that project via the spine. It never
//! file-purges the working tree; destructive purge stays the CLI op
//! `patele project rm --purge`.
//!
//! Auth: merged into [`super::stateful_router`], so the existing
//! `auth_layer` gate applies.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use patele_core::ProjectEntry;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::actions::{FormOrJson, InputMode};
use crate::state::AppState;

/// POST body — `slug` (required), `path` (required, absolute or
/// `~`-relative working-tree dir), `team` (optional, defaults `dev`).
///
/// Wire note: accepted as either `application/json` or
/// `application/x-www-form-urlencoded` (the [`FormOrJson`] extractor).
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProjectForm {
    pub slug: String,
    pub path: String,
    /// Project execution host. Omitted/empty means `local`.
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
}

/// 201 response body for a created project.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedProject {
    pub slug: String,
    pub host: String,
    pub path: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportProjectForm {
    pub host: String,
    pub remote_slug: String,
    #[serde(default)]
    pub slug: Option<String>,
}

/// `POST /api/v1/projects`
///
/// Mirrors `Gateway::create_project`'s sequence (validate slug →
/// bootstrap at the resolved dir → register in config.yaml) but does
/// **not** require a gateway: project scaffolding is pure disk/config
/// work. When a gateway *is* attached, a later `POST .../sessions` call
/// will lazily load the freshly-registered project (`/cd`-style), so we
/// don't need to push it into the in-memory roster here.
#[utoipa::path(
    post,
    path = "/api/v1/projects",
    tag = "projects",
    request_body(content = CreateProjectForm, description = "Project to create (JSON or x-www-form-urlencoded)"),
    responses(
        (status = 201, description = "Project created + registered", body = CreatedProject),
        (status = 200, description = "The directory already is a project the caller can see; that project is returned (one directory is one project)", body = CreatedProject),
        (status = 400, description = "Invalid slug or path"),
        (status = 409, description = "The directory already belongs to a project the caller cannot see"),
        (status = 500, description = "Scaffold or registry write failed"),
    ),
)]
pub(crate) async fn handle_create_project(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    FormOrJson(form, mode): FormOrJson<CreateProjectForm>,
) -> Response {
    let team = form
        .team
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dev")
        .to_string();

    let host = form
        .host
        .as_deref()
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .unwrap_or(patele_core::LOCAL_HOST)
        .to_string();

    // Validate the slug grammar and reserve a daemon-catalog identity. The
    // satellite may independently suffix its own wire slug.
    let base_slug = match patele_core::validate_slug_format(&form.slug) {
        Ok(s) => s,
        Err(err) => return create_error(StatusCode::BAD_REQUEST, format!("{err}"), mode),
    };
    let slug = match patele_core::pick_unused_project_slug(&app.paths.root, &base_slug) {
        Ok(slug) => slug,
        Err(err) => {
            return create_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("registry read failed: {err}"),
                mode,
            )
        }
    };

    if host != patele_core::LOCAL_HOST {
        if !identity.is_admin {
            return create_error(
                StatusCode::FORBIDDEN,
                "only the local administrator can create a remote project".to_string(),
                mode,
            );
        }
        return create_remote_project(&app, &identity, form, mode, slug, host, team).await;
    }

    // Resolve the local working-tree dir.
    // - Regular users supply ONE folder name, created under their own
    //   `<workspace_root>/<username>/` directory.
    // - The local administrator may supply an absolute system directory
    //   starting with `/` (a plain folder name goes under the admin's own
    //   workspace directory).
    let workspace_user = workspace_username(&app, &identity);
    let abs = match patele_core::workspaces::resolve_workspace_dir(
        &app.paths,
        &workspace_user,
        &form.path,
        identity.is_admin,
    ) {
        Ok(p) => p,
        Err(err) => return create_error(StatusCode::BAD_REQUEST, err, mode),
    };
    let workspace_user_for_blocking = workspace_user.clone();

    // 4. Bootstrap on disk (leaves existing user files alone; creates the
    //    dir when empty) then register in config.yaml.
    let paths = app.paths.clone();
    let abs_for_blocking = abs.clone();
    let base_slug_for_blocking = base_slug.clone();
    let team_for_blocking = form
        .team
        .as_deref()
        .map(str::trim)
        .filter(|team| !team.is_empty())
        .map(str::to_owned);
    // v0.8.18 档1 — bind the new project to its creating web user
    // (`user:<id>`; admin → the shared `web-api` pool). Project is the unit of
    // ownership; its sessions inherit it.
    let owner_for_blocking = identity.owner_tag();
    let scaffold = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        // Picking a free catalogue slug and registering it are two steps; a
        // concurrent create can take the same slug in between. `create_project`
        // refuses to overwrite another project's slug entry, so retry with the
        // next free suffix instead of losing either workspace.
        for _ in 0..8 {
            let slug = patele_core::pick_unused_project_slug(&paths.root, &base_slug_for_blocking)?;
            // Scaffold + owner stamp (binds the project to its creator so the
            // tenant can see its own project) + config.yaml registration, as
            // one shared creation path (issue #222).
            match patele_core::create_project(
                &paths,
                &patele_core::NewProject {
                    slug: &slug,
                    dir: &abs_for_blocking,
                    team: team_for_blocking.as_deref(),
                    owner: Some(&owner_for_blocking),
                },
            ) {
                Ok(_) => {}
                Err(err)
                    if err
                        .downcast_ref::<patele_core::ProjectSlugTaken>()
                        .is_some() =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
            // Persist workspace metadata: an admin-added directory outside the
            // creator's own workspace root is an "external workspace" and is
            // recorded in `.patele/state.json` (the catalog already stores its
            // path), so it is re-read on the next startup.
            let inside_own = patele_core::workspaces::is_within_user_workspace(
                &paths,
                &workspace_user_for_blocking,
                &abs_for_blocking,
            );
            patele_core::workspaces::set_external_workspace_metadata(
                &abs_for_blocking,
                !inside_own,
            )?;
            return Ok(slug);
        }
        anyhow::bail!("could not allocate a free project slug after 8 attempts")
    })
    .await;

    match scaffold {
        Ok(Ok(slug)) => {
            let body = CreatedProject {
                slug: slug.clone(),
                host: patele_core::LOCAL_HOST.to_string(),
                path: abs.display().to_string(),
            };
            match mode {
                // Both modes return 201 with the created resource — the
                // form path here is API (not htmx), so a redirect would be
                // wrong; a 201 + JSON body is the honest REST shape.
                InputMode::Form | InputMode::Json => {
                    (StatusCode::CREATED, Json(body)).into_response()
                }
            }
        }
        Ok(Err(err)) => {
            // One directory is one project (#239): a retry or a second create
            // on the same directory gets the project already there.
            if let Some(taken) = err.downcast_ref::<patele_core::ProjectDirTaken>() {
                return existing_project_response(
                    &app,
                    &identity,
                    &taken.slug,
                    patele_core::LOCAL_HOST,
                    &taken.dir,
                    DIR_TAKEN,
                    mode,
                );
            }
            tracing::error!(%slug, %err, "create_project scaffold/register failed");
            create_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("create failed: {err}"),
                mode,
            )
        }
        Err(err) => {
            tracing::error!(%slug, ?err, "create_project worker failed");
            create_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "create worker failed".to_string(),
                mode,
            )
        }
    }
}

async fn create_remote_project(
    app: &AppState,
    identity: &crate::auth::Identity,
    form: CreateProjectForm,
    mode: InputMode,
    slug: String,
    host: String,
    team: String,
) -> Response {
    let remote_path = std::path::PathBuf::from(form.path.trim());
    if !remote_path.is_absolute() {
        return create_error(
            StatusCode::BAD_REQUEST,
            "path must be absolute on the satellite".to_string(),
            mode,
        );
    }
    let registry = match patele_core::HostRegistry::load(&app.paths.host_registry_path()) {
        Ok(registry) => registry,
        Err(err) => {
            return create_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("host registry read failed: {err}"),
                mode,
            )
        }
    };
    let Some(record) = registry.get(&host) else {
        return create_error(StatusCode::NOT_FOUND, format!("unknown host: {host}"), mode);
    };
    if !record.is_online(patele_core::DEFAULT_HEARTBEAT_TTL_SECS) {
        return create_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("host `{host}` is offline"),
            mode,
        );
    }
    if !app.host_hub.is_connected(&host) {
        return create_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("host `{host}` has no live control channel"),
            mode,
        );
    }

    let result = match app
        .host_hub
        .request_project_init(&host, form.path.trim(), &slug)
        .await
    {
        Ok(result) => result,
        Err(err) => {
            let message = format!("remote project creation failed: {err}");
            let status = if message.contains("did not respond") {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return create_error(status, message, mode);
        }
    };
    if !result.ok {
        return create_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "satellite project creation failed: {}",
                result.error.unwrap_or_else(|| "unknown error".to_string())
            ),
            mode,
        );
    }
    let Some(remote_slug) = result.slug.filter(|value| !value.is_empty()) else {
        return create_error(
            StatusCode::BAD_GATEWAY,
            "satellite returned success without a slug".to_string(),
            mode,
        );
    };
    let Some(remote_path) = result.path.map(std::path::PathBuf::from) else {
        return create_error(
            StatusCode::BAD_GATEWAY,
            "satellite returned success without a path".to_string(),
            mode,
        );
    };
    if !remote_path.is_absolute() {
        return create_error(
            StatusCode::BAD_GATEWAY,
            "satellite returned a non-absolute project path".to_string(),
            mode,
        );
    }

    // The satellite answers a directory it already has with that project's
    // slug (#239); a remote project already in the catalog is returned, not
    // cataloged twice.
    match patele_core::load_patele_config(&app.paths.root) {
        Ok(config) => {
            if let Some(existing) = cataloged_remote(&config, &host, &remote_slug) {
                return existing_project_response(
                    app,
                    identity,
                    &existing.slug,
                    &existing.host,
                    &existing.path,
                    DIR_TAKEN,
                    mode,
                );
            }
        }
        Err(err) => {
            return create_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("registry read failed: {err}"),
                mode,
            )
        }
    }

    let data_home = app.paths.projects_root.join(&slug);
    let owner = identity.owner_tag();
    let root = app.paths.root.clone();
    let slug_for_write = slug.clone();
    let host_for_write = host.clone();
    let remote_slug_for_write = remote_slug.clone();
    let remote_path_for_write = remote_path.clone();
    let data_home_for_write = data_home.clone();
    let write = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        patele_core::ensure_project_data_home(&data_home_for_write, &slug_for_write, Some(owner))?;
        patele_core::upsert_project_in_config(
            &root,
            ProjectEntry {
                slug: slug_for_write,
                path: data_home_for_write,
                host: host_for_write,
                remote_slug: Some(remote_slug_for_write),
                remote_path: Some(remote_path_for_write),
                team,
                installed_at: chrono::Utc::now(),
            },
        )?;
        Ok(())
    })
    .await;
    match write {
        Ok(Ok(())) => (
            StatusCode::CREATED,
            Json(CreatedProject {
                slug,
                host,
                path: data_home.display().to_string(),
            }),
        )
            .into_response(),
        Ok(Err(err)) => create_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("catalog registration failed: {err}"),
            mode,
        ),
        Err(err) => create_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("catalog registration worker failed: {err}"),
            mode,
        ),
    }
}

/// `DELETE /api/v1/projects/{slug}`
///
/// Deregister-only: remove the slug from `config.yaml`, then (when a
/// gateway is attached) stop every live session belonging to that
/// project via the spine. 404 when the slug is not registered. Never
/// file-purges. Returns `{ "removed": true }` on success.
#[utoipa::path(
    delete,
    path = "/api/v1/projects/{slug}",
    tag = "projects",
    params(("slug" = String, Path, description = "Project slug to deregister")),
    responses(
        (status = 200, description = "Deregistered; `{removed, sessions_stopped[]}`", body = serde_json::Value),
        (status = 404, description = "Slug not registered"),
        (status = 500, description = "Deregister failed"),
    ),
)]
pub(crate) async fn handle_delete_project(
    State(app): State<AppState>,
    Path(slug): Path<String>,
) -> Response {
    // 1. Deregister from config.yaml. `false` = slug wasn't present → 404.
    match patele_core::remove_project_from_config(&app.paths.root, &slug) {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("project not registered: {slug}")})),
            )
                .into_response();
        }
        Err(err) => {
            tracing::error!(%slug, %err, "remove_project_from_config failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("deregister failed: {err}")})),
            )
                .into_response();
        }
    }

    // 2. Stop every live session for this project via the spine, if a
    //    gateway is attached. Snapshot the sids under one lock (session_
    //    views is sync), then stop them (each stop_session is async, held
    //    under the same lock — the gateway access pattern from the spine).
    //    No gateway (standalone internal-web path) ⇒ skip; deregister
    //    alone is the meaningful effect there.
    let mut stopped: Vec<String> = Vec::new();
    if let Some(gw) = app.gateway.as_ref() {
        let sids: Vec<String> = gw
            .lock()
            .await
            .session_views()
            .into_iter()
            .filter(|v| v.project == slug)
            .map(|v| v.sid)
            .collect();
        // A body left over from a restart is ended off the gateway lock (the
        // kill can take the whole SIGTERM grace); the stop below finds it gone.
        for sid in &sids {
            if let Err(err) =
                patele_im::gateway::Gateway::end_detached_body_shared(gw, sid, "stopping").await
            {
                tracing::warn!(%slug, %sid, %err, "ending a detached body during project delete failed; the stop retries it");
            }
        }
        let mut guard = gw.lock().await;
        for sid in sids {
            // The project is being deregistered wholesale, so the stop's
            // own record of what it cut short has nowhere left to be read.
            match guard.stop_session_detached(&sid).await {
                Ok(_) => stopped.push(sid),
                Err(err) => {
                    // Best-effort: a session that vanished mid-teardown
                    // shouldn't fail the deregister (already removed from
                    // config). Log + continue.
                    tracing::warn!(%slug, %sid, %err, "stop_session during project delete failed");
                }
            }
        }
    }

    Json(serde_json::json!({
        "removed": true,
        "sessions_stopped": stopped,
    }))
    .into_response()
}

/// The refusal for a directory that already belongs to a project the caller
/// cannot see. It names nothing about that project.
const DIR_TAKEN: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    "this directory already belongs to another project",
);

/// The catalog entry for satellite `host`'s project `remote_slug`, if any.
fn cataloged_remote<'a>(
    config: &'a patele_core::PateleConfig,
    host: &str,
    remote_slug: &str,
) -> Option<&'a ProjectEntry> {
    config
        .projects
        .iter()
        .find(|entry| entry.host == host && entry.remote_slug.as_deref() == Some(remote_slug))
}

/// A create or import that lands on a project already in the catalog answers
/// idempotently: `200` with that project when the caller can see it (same
/// ownership policy as every project read), `denied` otherwise.
fn existing_project_response(
    app: &AppState,
    identity: &crate::auth::Identity,
    slug: &str,
    host: &str,
    path: &std::path::Path,
    denied: (StatusCode, &str),
    mode: InputMode,
) -> Response {
    let state =
        patele_core::ProjectState::load(&patele_core::PatelePaths::project_state_in(path)).ok();
    let username = crate::routes::api_v1::workspace_username_for_identity(app, identity);
    let visible = state.as_ref().is_some_and(|state| {
        crate::routes::api_v1::project_visible_to_identity(
            app,
            identity,
            username.as_deref(),
            state,
            path,
        )
    });
    if !visible {
        return create_error(denied.0, denied.1.to_string(), mode);
    }
    (
        StatusCode::OK,
        Json(CreatedProject {
            slug: slug.to_string(),
            host: host.to_string(),
            path: path.display().to_string(),
        }),
    )
        .into_response()
}

/// Shared POST error responder honoring the [`FormOrJson`] mode
/// convention: form ⇒ plain text, JSON ⇒ `{ "ok": false, "error": ... }`.
fn create_error(status: StatusCode, msg: String, mode: InputMode) -> Response {
    match mode {
        InputMode::Form => (status, msg).into_response(),
        InputMode::Json => {
            (status, Json(serde_json::json!({"ok": false, "error": msg}))).into_response()
        }
    }
}

/// The username whose workspace directory applies to this caller.
///
/// A tenant resolves through its tenant record (identity id → handle); the
/// admin uses the admin account's handle when present (falling back to
/// `admin` on a tenant-less / `--no-auth` install).
fn workspace_username(app: &AppState, identity: &crate::auth::Identity) -> String {
    let reg = patele_core::tenants::TenantRegistry::load(&app.paths.users_dir());
    if identity.is_admin {
        reg.list()
            .iter()
            .find(|t| t.role == patele_core::tenants::UserRole::Admin)
            .map(|t| t.handle.clone())
            .unwrap_or_else(|| "admin".to_string())
    } else {
        reg.by_id(&identity.id)
            .map(|t| t.handle.clone())
            .unwrap_or_else(|| identity.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patele_core::tenants::{TenantRegistry, UserRole};
    use patele_core::PatelePaths;

    fn paths(tmp: &tempfile::TempDir) -> PatelePaths {
        PatelePaths {
            root: tmp.path().join(".patele"),
            projects_root: tmp.path().join("projects"),
        }
    }

    #[test]
    fn workspace_username_resolves_tenant_handle_and_admin_handle() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = paths(&tmp);
        let mut reg = TenantRegistry::default();
        let alice = reg.add("alice");
        let admin = reg.add("Boss1");
        reg.set_role(&admin.id, UserRole::Admin);
        reg.save(&paths.users_dir()).unwrap();
        let app = AppState::new(paths);
        let alice_identity = crate::auth::Identity::tenant(alice.id.clone());
        assert_eq!(workspace_username(&app, &alice_identity), "alice");
        let admin_identity = crate::auth::Identity::admin();
        assert_eq!(workspace_username(&app, &admin_identity), "Boss1");
    }
}
