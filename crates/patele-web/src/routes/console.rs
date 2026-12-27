//! Settings → 控制台 API: chat-style bash console (admin/operator only).
//!
//! - `GET  /api/v1/console`           — snapshot of the bounded history
//! - `GET  /api/v1/console/events`    — SSE stream (snapshot + live entries)
//! - `POST /api/v1/console/exec`      — submit one bash command
//! - `POST /api/v1/console/interrupt` — stop the running command
//! - `POST /api/v1/console/clear`     — clear the history records

use std::convert::Infallible;
use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, FromRequestParts, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension, Json,
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast;

use crate::console::{ConsoleError, ConsoleEvent};
use crate::state::AppState;

/// The peer socket address, when the server was started with connect-info
/// (`serve()` does; plain test/embedded `axum::serve` routers have none).
pub(crate) struct PeerAddr(pub(crate) Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerAddr {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0),
        ))
    }
}

/// The ONE console/admin gate. Beyond `is_admin`, when auth is DISABLED
/// (loopback default or explicit `--no-auth`) the console is still refused for
/// any non-loopback peer: a shell running arbitrary commands as the daemon OS
/// user must never be reachable from the LAN just because `--no-auth` was set.
/// Loopback / no-auth with a loopback (or unknown, e.g. embedded test server)
/// peer stays the single-user owner posture.
pub(crate) fn console_access_denied(
    auth_enabled: bool,
    identity: &crate::auth::Identity,
    peer: Option<SocketAddr>,
) -> Option<Response> {
    if let Some(deny) = crate::auth::deny_non_admin(identity) {
        return Some(deny);
    }
    if !auth_enabled {
        if let Some(addr) = peer {
            if !addr.ip().is_loopback() {
                return Some(
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "the console requires authentication on a non-loopback bind",
                            "code": "console_auth_required",
                        })),
                    )
                        .into_response(),
                );
            }
        }
    }
    None
}

fn console_gate(
    app: &AppState,
    identity: &crate::auth::Identity,
    peer: &PeerAddr,
) -> Option<Response> {
    console_access_denied(app.auth.enabled, identity, peer.0)
}

/// `GET /api/v1/console` — the current console history snapshot.
#[utoipa::path(
    get,
    path = "/api/v1/console",
    tag = "console",
    responses(
        (status = 200, description = "Console snapshot `{entries, running?, user, shell, max_lines}`", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
        (status = 500, description = "Console worker unavailable"),
    ),
)]
pub(crate) async fn handle_console(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    match app.console.handle().await {
        Ok(handle) => Json(handle.snapshot()).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": err})),
        )
            .into_response(),
    }
}

/// `GET /api/v1/console/events` — SSE stream of console changes.
///
/// Sends a full `snapshot` first (and again after a broadcast lag / reconnect),
/// then live `start` / `output` / `done` / `cleared` frames.
#[utoipa::path(
    get,
    path = "/api/v1/console/events",
    tag = "console",
    responses(
        (status = 200, description = "SSE stream (`snapshot`, `start`, `output`, `done`, `cleared`)", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
    ),
)]
pub(crate) async fn handle_console_events(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    let handle = match app.console.handle().await {
        Ok(handle) => handle,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err})),
            )
                .into_response();
        }
    };
    // Subscribe FIRST, then snapshot: a command finishing between the two used
    // to fall into the gap and be lost from the live stream forever.
    let rx = handle.subscribe();
    let initial = handle.snapshot();
    let initial_event = Event::default()
        .event("snapshot")
        .data(serde_json::to_string(&initial).unwrap_or_else(|_| "{}".to_string()));
    let initial_stream =
        futures::stream::once(async move { Ok::<Event, Infallible>(initial_event) });
    let live = futures::stream::unfold((rx, handle), |(mut rx, handle)| async move {
        match rx.recv().await {
            Ok(event) => Some((
                Ok::<Event, Infallible>(console_sse_frame(event)),
                (rx, handle),
            )),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // A slow consumer missed transient output frames: re-send the
                // authoritative snapshot, then keep streaming.
                let snapshot = handle.snapshot();
                let event = Event::default()
                    .event("snapshot")
                    .data(serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string()));
                Some((Ok(event), (rx, handle)))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    Sse::new(initial_stream.chain(live))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn console_sse_frame(event: ConsoleEvent) -> Event {
    match event {
        ConsoleEvent::EntryStart(entry) => Event::default()
            .event("start")
            .data(serde_json::to_string(&entry).unwrap_or_else(|_| "{}".to_string())),
        ConsoleEvent::Output { id, chunk } => Event::default()
            .event("output")
            .data(json!({"id": id, "chunk": chunk}).to_string()),
        ConsoleEvent::EntryDone(entry) => Event::default()
            .event("done")
            .data(serde_json::to_string(&entry).unwrap_or_else(|_| "{}".to_string())),
        ConsoleEvent::Cleared => Event::default().event("cleared").data("{}"),
        ConsoleEvent::ShellChanged(shell) => Event::default()
            .event("shell")
            .data(json!({"shell": shell}).to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConsoleExecBody {
    command: String,
}

/// `POST /api/v1/console/exec` — submit one command to the bash console.
#[utoipa::path(
    post,
    path = "/api/v1/console/exec",
    tag = "console",
    request_body = serde_json::Value,
    responses(
        (status = 202, description = "Accepted `{accepted:true, id}`", body = serde_json::Value),
        (status = 400, description = "Empty or oversized command"),
        (status = 403, description = "Admin/operator only"),
        (status = 409, description = "A command is still running"),
    ),
)]
pub(crate) async fn handle_console_exec(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Json(body): Json<ConsoleExecBody>,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    let command = body.command.trim_end_matches(['\r', '\n']).to_string();
    if command.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "command is empty"})),
        )
            .into_response();
    }
    if command.len() > crate::console::MAX_COMMAND_BYTES || command.contains('\0') {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "command is too large or contains NUL"})),
        )
            .into_response();
    }
    let handle = match app.console.handle().await {
        Ok(handle) => handle,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err})),
            )
                .into_response();
        }
    };
    match handle.exec(command).await {
        Ok(id) => (
            StatusCode::ACCEPTED,
            Json(json!({"accepted": true, "id": id})),
        )
            .into_response(),
        Err(ConsoleError::Busy(message)) => (
            StatusCode::CONFLICT,
            Json(json!({"error": message, "code": "console_busy"})),
        )
            .into_response(),
        Err(ConsoleError::Other(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
    }
}

/// `POST /api/v1/console/clear` — clear the console history records.
#[utoipa::path(
    post,
    path = "/api/v1/console/clear",
    tag = "console",
    responses(
        (status = 200, description = "Cleared `{cleared:true}`", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
    ),
)]
pub(crate) async fn handle_console_clear(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    let handle = match app.console.handle().await {
        Ok(handle) => handle,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err})),
            )
                .into_response();
        }
    };
    match handle.clear().await {
        Ok(()) => Json(json!({"cleared": true})).into_response(),
        Err(ConsoleError::Other(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(ConsoleError::Busy(message)) => {
            (StatusCode::CONFLICT, Json(json!({"error": message}))).into_response()
        }
    }
}

/// `POST /api/v1/console/interrupt` — stop the running command (the shell is
/// restarted fresh for the next command).
#[utoipa::path(
    post,
    path = "/api/v1/console/interrupt",
    tag = "console",
    responses(
        (status = 200, description = "Interrupt result `{interrupted}`", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
    ),
)]
pub(crate) async fn handle_console_interrupt(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    let handle = match app.console.handle().await {
        Ok(handle) => handle,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err})),
            )
                .into_response();
        }
    };
    match handle.interrupt().await {
        Ok(interrupted) => Json(json!({"interrupted": interrupted})).into_response(),
        Err(ConsoleError::Other(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": message})),
        )
            .into_response(),
        Err(ConsoleError::Busy(message)) => {
            (StatusCode::CONFLICT, Json(json!({"error": message}))).into_response()
        }
    }
}

// ── Settings → 控制台 files (admin-only, rooted at the console cwd) ────────────

use super::files;
use axum::extract::{Path as AxPath, Query, Request};
use axum::http::HeaderMap;

async fn console_files_root(
    app: &AppState,
    identity: &crate::auth::Identity,
    peer: &PeerAddr,
) -> Result<std::path::PathBuf, Box<Response>> {
    if let Some(deny) = console_gate(app, identity, peer) {
        return Err(Box::new(deny));
    }
    // Read the tracked cwd WITHOUT lazily spawning the shell just to list
    // files (the console actor starts on the first command, not on a listing).
    app.console.current_cwd().canonicalize().map_err(|_| {
        Box::new(
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "console working directory not found"})),
            )
                .into_response(),
        )
    })
}

/// `GET /api/v1/console/files` — file tree rooted at the console's cwd.
#[utoipa::path(
    get,
    path = "/api/v1/console/files",
    tag = "console",
    params(("dir" = Option<String>, Query, description = "Optional subdirectory to list on demand")),
    responses(
        (status = 200, description = "Bounded file tree", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
        (status = 404, description = "Console working directory missing"),
    ),
)]
pub(crate) async fn handle_console_files(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Query(query): Query<files::FilesQuery>,
) -> Response {
    let root = match console_files_root(&app, &identity, &peer).await {
        Ok(root) => root,
        Err(response) => return *response,
    };
    match files::file_tree_for(&root, query.dir.as_deref()).await {
        Ok(tree) => Json(tree).into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}

/// `GET /api/v1/console/file` — read one UTF-8/binary file under the console cwd.
#[utoipa::path(
    get,
    path = "/api/v1/console/file",
    tag = "console",
    params(("path" = String, Query)),
    responses(
        (status = 200, description = "UTF-8 source or binary metadata", body = serde_json::Value),
        (status = 403, description = "Admin/operator only or path outside root"),
        (status = 413, description = "File exceeds 2 MiB"),
    ),
)]
pub(crate) async fn handle_console_file(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Query(query): Query<files::FileQuery>,
) -> Response {
    let root = match console_files_root(&app, &identity, &peer).await {
        Ok(root) => root,
        Err(response) => return *response,
    };
    match files::file_content_for(&root, &query.path).await {
        Ok(content) => Json(content).into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}

/// `POST /api/v1/console/files/preview` — mint a preview capability.
#[utoipa::path(
    post,
    path = "/api/v1/console/files/preview",
    tag = "console",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Preview link `{url, expires_in}`", body = serde_json::Value),
        (status = 403, description = "Admin/operator only"),
        (status = 404, description = "Preview document not found"),
    ),
)]
pub(crate) async fn handle_console_mint_preview(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Json(body): Json<files::PreviewRequest>,
) -> Response {
    let root = match console_files_root(&app, &identity, &peer).await {
        Ok(root) => root,
        Err(response) => return *response,
    };
    match files::mint_preview_for(&app, "console", &root, identity, &body.path).await {
        Ok(link) => Json(link).into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}

/// `GET /api/v1/console/files/preview/{ticket}/{*path}` — serve a preview.
#[utoipa::path(
    get,
    path = "/api/v1/console/files/preview/{ticket}/{*path}",
    tag = "console",
    params(("ticket" = String, Path), ("path" = String, Path)),
    responses(
        (status = 200, description = "Sandboxed preview or relative asset"),
        (status = 401, description = "Preview expired"),
    ),
)]
pub(crate) async fn handle_console_preview(
    State(app): State<AppState>,
    AxPath((ticket, relative)): AxPath<(String, String)>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    headers: HeaderMap,
) -> Response {
    if let Some(deny) = console_gate(&app, &identity, &peer) {
        return deny;
    }
    files::serve_preview_for(&app, "console", &ticket, &relative, &identity, &headers).await
}

/// `GET /api/v1/console/files/download?path=...` — download a file as attachment.
#[utoipa::path(
    get,
    path = "/api/v1/console/files/download",
    tag = "console",
    params(("path" = String, Query)),
    responses(
        (status = 200, description = "File bytes as an attachment download"),
        (status = 403, description = "Admin/operator only or path outside root"),
        (status = 404, description = "File not found"),
    ),
)]
pub(crate) async fn handle_console_file_download(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Query(query): Query<files::FileQuery>,
) -> Response {
    let root = match console_files_root(&app, &identity, &peer).await {
        Ok(root) => root,
        Err(response) => return *response,
    };
    files::download_file_response(&root, &query.path).await
}

/// `POST /api/v1/console/files/upload?name=...` — upload into the console cwd.
#[utoipa::path(
    post,
    path = "/api/v1/console/files/upload",
    tag = "console",
    params(("name" = Option<String>, Query)),
    request_body(content = String, description = "Raw file bytes (100 MiB cap)"),
    responses(
        (status = 201, description = "Stored `{name, path, size}`", body = serde_json::Value),
        (status = 400, description = "Empty body or invalid file name"),
        (status = 403, description = "Admin/operator only"),
        (status = 413, description = "Body exceeds the 100 MiB cap"),
    ),
)]
pub(crate) async fn handle_console_file_upload(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
    peer: PeerAddr,
    Query(query): Query<files::UploadNameQuery>,
    req: Request,
) -> Response {
    let root = match console_files_root(&app, &identity, &peer).await {
        Ok(root) => root,
        Err(response) => return *response,
    };
    match files::save_file_upload(&root, query.name.as_deref(), req.into_body()).await {
        Ok(saved) => (
            StatusCode::CREATED,
            Json(json!({
                "name": saved.name,
                "path": saved.path,
                "size": saved.size,
            })),
        )
            .into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::auth::Identity;

    #[test]
    fn console_gate_requires_admin_and_loopback_when_auth_is_disabled() {
        let admin = Identity::admin();
        let tenant = Identity::tenant("alice".to_string());
        let lan: SocketAddr = "192.168.1.9:5000".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        // Auth enabled: admin-only (peer is irrelevant).
        assert!(console_access_denied(true, &admin, Some(lan)).is_none());
        assert!(console_access_denied(true, &tenant, Some(loopback)).is_some());
        // Auth disabled: loopback/unknown peers keep the local-owner posture …
        assert!(console_access_denied(false, &admin, Some(loopback)).is_none());
        assert!(console_access_denied(false, &admin, None).is_none());
        // … but a LAN peer is refused even without auth.
        assert!(console_access_denied(false, &admin, Some(lan)).is_some());
    }
}
