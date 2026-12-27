//! Web composer attachments.
//!
//! - `POST /api/v1/projects/{slug}/uploads?name=<file>` → save the raw request
//!   body to `<project_dir>/.patele/uploads/`, reply `{path, kind, name, size}`
//!
//! The upload is step 1 of the two-step attachment flow (vendor-generic by
//! construction): the SPA uploads each picked file here the moment it is
//! attached, then names the returned `path` in the turn's `attachments[]`
//! (`POST /sessions/{sid}/turn`), which appends the SAME
//! `[attachment image_path|file_path="…"]` turn-text lines the IM inbound path
//! emits — every vendor session already knows to `Read` those paths (patele
//! MCP instructions), so no per-vendor plumbing exists anywhere.
//!
//! Files land under the project's patele-owned dotdir (`.patele/uploads/`, in
//! the project's `.gitignore` via init), NOT the global IM staging dir, so a
//! project's uploads live and die with the project and the per-project ACL
//! (`auth::project_acl_layer`, automatic for every `/projects/{slug}/*` route)
//! is the exact upload permission.
//!
//! Remote-host projects (v0.9.2 host-binding) are rejected with a readable
//! error: the daemon-side file would not exist on the satellite that executes
//! the session. Same honesty posture as the exec layer's explicit
//! NotImplemented verdicts — no silent half-support.

use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::state::AppState;

/// Cap on one uploaded attachment. Matches the "screenshots + logs + small
/// docs" chat use case while bounding the request; the IM side (Telegram bot
/// API) tops out at 20 MB, so parity plus headroom.
pub(crate) const UPLOAD_BODY_LIMIT: usize = 25 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadPathError {
    NotFound,
    OutsideUploads,
}

/// Resolve one existing upload and prove that its canonical target stays
/// under this project's canonical uploads directory. This is the single path
/// guard for both the turn write side and the browser read side, including
/// symlinks and `..` components.
pub(crate) fn canonical_project_upload(
    project_dir: &std::path::Path,
    candidate: &std::path::Path,
) -> Result<std::path::PathBuf, UploadPathError> {
    let canonical = candidate
        .canonicalize()
        .map_err(|_| UploadPathError::NotFound)?;
    // Resolve the candidate first. If it exists but the project has no
    // uploads directory, it is necessarily outside the allowed root. This
    // preserves the turn-write face's readable outside-uploads contract.
    let root = patele_im::transport::project_uploads_dir(project_dir)
        .canonicalize()
        .map_err(|_| UploadPathError::OutsideUploads)?;
    if !canonical.starts_with(&root) {
        return Err(UploadPathError::OutsideUploads);
    }
    if !canonical.is_file() {
        return Err(UploadPathError::NotFound);
    }
    Ok(canonical)
}

/// Stream a request body to `tmp` without buffering it in RAM, enforcing
/// `max_bytes`. Removes the temp file on failure; returns the byte count.
pub(crate) async fn stream_body_to_file(
    body: axum::body::Body,
    tmp: &std::path::Path,
    max_bytes: usize,
) -> Result<u64, (StatusCode, String)> {
    let mut file = tokio::fs::File::create(tmp).await.map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("create upload temp: {err}"),
        )
    })?;
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                drop(file);
                let _ = tokio::fs::remove_file(tmp).await;
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("body too large or unreadable: {err}"),
                ));
            }
        };
        total += chunk.len() as u64;
        if total > max_bytes as u64 {
            drop(file);
            let _ = tokio::fs::remove_file(tmp).await;
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("body too large or unreadable: exceeds {max_bytes} bytes"),
            ));
        }
        if let Err(err) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(tmp).await;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("write upload: {err}"),
            ));
        }
    }
    if total == 0 {
        drop(file);
        let _ = tokio::fs::remove_file(tmp).await;
        return Err((StatusCode::BAD_REQUEST, "empty upload body".to_string()));
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(tmp).await;
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("write upload: {err}"),
        ));
    }
    Ok(total)
}

/// Query params for the upload POST. `name` is the original client file name
/// (sanitized server-side before it touches the filesystem).
#[derive(Debug, Deserialize)]
pub(crate) struct UploadQuery {
    name: Option<String>,
}

/// Reject an unknown project with a 404 JSON body.
fn reject_unknown_project(app: &AppState, slug: &str) -> Option<Response> {
    if app.paths.project_state(slug).exists() {
        return None;
    }
    Some(
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("project not found: {slug}")})),
        )
            .into_response(),
    )
}

/// The project's catalog host binding (`"local"` when unregistered — every
/// test fixture and pre-v0.9.2 entry deserializes as local).
pub(crate) fn project_host(app: &AppState, slug: &str) -> String {
    patele_core::config::load(&app.paths.root)
        .ok()
        .and_then(|cfg| cfg.projects.into_iter().find(|p| p.slug == slug))
        .map(|p| p.host)
        .unwrap_or_else(|| "local".to_string())
}

/// Classify an upload as image vs. generic file — content-type first
/// (`image/*`), file extension as fallback. Pure.
pub(crate) fn classify_upload(
    content_type: &str,
    name: &str,
) -> patele_im::transport::AttachmentKind {
    if content_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("image/")
    {
        return patele_im::transport::AttachmentKind::Image;
    }
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" => {
            patele_im::transport::AttachmentKind::Image
        }
        _ => patele_im::transport::AttachmentKind::File,
    }
}

/// `POST /api/v1/projects/{slug}/uploads?name=<file>`
///
/// Saves the raw request body (any content-type; 25 MiB cap) to
/// `<project_dir>/.patele/uploads/<millis>-<sanitized-name>` and replies
/// `201 {path, kind, name, size}`. The returned `path` is what the SPA later
/// names in the turn's `attachments[]`. Auth: the project ACL middleware
/// covers this route like every `/projects/{slug}/*` face.
#[utoipa::path(
    post,
    path = "/api/v1/projects/{slug}/uploads",
    tag = "sessions",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("name" = Option<String>, Query, description = "Original file name (sanitized server-side)"),
    ),
    request_body(content = String, description = "Raw file bytes (any content-type; 25 MiB cap)"),
    responses(
        (status = 201, description = "Stored. `{path, kind: \"image\"|\"file\", name, size}`", body = serde_json::Value),
        (status = 400, description = "Empty body / remote-host project"),
        (status = 404, description = "Unknown project"),
        (status = 413, description = "Body exceeds the 25 MiB cap"),
    ),
)]
pub(crate) async fn handle_project_upload(
    State(app): State<AppState>,
    Path(slug): Path<String>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Response {
    if let Some(deny) = reject_unknown_project(&app, &slug) {
        return deny;
    }
    // Remote-host project → the saved file would not exist on the satellite
    // that executes this project's sessions. Fail fast and readable.
    let host = project_host(&app, &slug);
    if host != "local" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!(
                    "project `{slug}` runs on remote host `{host}` — attachments are not yet \
                     supported for remote projects"
                )
            })),
        )
            .into_response();
    }
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();
    let project_dir = app.paths.project_dir(&slug);
    let requested_name = q.name.as_deref().unwrap_or("upload.bin");
    let dir = patele_im::transport::project_uploads_dir(&project_dir);
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("create uploads dir: {err}")})),
        )
            .into_response();
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp_seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".patele-upload-{}-{tmp_seq}.part",
        std::process::id()
    ));
    let size = match stream_body_to_file(req.into_body(), &tmp, UPLOAD_BODY_LIMIT).await {
        Ok(size) => size,
        Err((status, message)) => {
            return (status, Json(serde_json::json!({"error": message}))).into_response();
        }
    };
    // Millis prefix keeps names unique + chronologically sorted; concurrent
    // same-ms same-name uploads claim their destination atomically via
    // `hard_link`, bumping a numeric suffix on EEXIST instead of clobbering.
    let millis = chrono::Utc::now().timestamp_millis();
    let sanitized = patele_im::transport::sanitize_attachment_name(requested_name);
    let name_base = if sanitized.is_empty() {
        "upload.bin".to_string()
    } else {
        sanitized
    };
    let mut bump = 0u32;
    let path = loop {
        let candidate = if bump == 0 {
            format!("{millis}-{name_base}")
        } else {
            format!("{millis}-{bump}-{name_base}")
        };
        let path = dir.join(&candidate);
        match tokio::fs::hard_link(&tmp, &path).await {
            Ok(()) => break path,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                bump += 1;
                if bump > 10_000 {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "too many uploads with the same name"})),
                    )
                        .into_response();
                }
            }
            Err(_) => {
                // Filesystem without hard links: fall back to rename with a
                // last existence check (best effort).
                let path = if path.exists() {
                    dir.join(format!("{millis}-{}-{name_base}", bump + 1))
                } else {
                    path
                };
                if let Err(err) = tokio::fs::rename(&tmp, &path).await {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("store upload: {err}")})),
                    )
                        .into_response();
                }
                break path;
            }
        }
    };
    let name = name_base;
    if let Err(err) = tokio::fs::remove_file(&tmp).await {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(error = %err, "cleanup upload temp file failed");
        }
    }
    let kind = classify_upload(&content_type, &name);
    let kind_str = match kind {
        patele_im::transport::AttachmentKind::Image => "image",
        patele_im::transport::AttachmentKind::File => "file",
    };
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "path": path.to_string_lossy(),
            "kind": kind_str,
            "name": name,
            "size": size,
        })),
    )
        .into_response()
}

/// `GET /api/v1/projects/{slug}/uploads/{name}`
///
/// Streams one project-owned attachment after canonical containment checks.
/// Browser-safe media (raster images, audio, video) is served inline with its
/// media content type and supports single HTTP Range requests (so `<video>` /
/// `<audio>` in the chat transcript can play and seek); every other file
/// (including SVG) is forced to an opaque download. The route shape is
/// deliberately project-scoped so `auth::project_acl_layer` gates it.
#[utoipa::path(
    get,
    path = "/api/v1/projects/{slug}/uploads/{name}",
    tag = "sessions",
    params(
        ("slug" = String, Path, description = "Project slug"),
        ("name" = String, Path, description = "Stored upload basename"),
    ),
    responses(
        (status = 200, description = "Raw attachment bytes (images/audio/video inline with Range support; all other types download)"),
        (status = 206, description = "Partial content for a `Range` request"),
        (status = 416, description = "Unsatisfiable `Range`"),
        (status = 400, description = "Invalid/outside-uploads path or remote-host project"),
        (status = 404, description = "Unknown project or missing attachment"),
    ),
)]
pub(crate) async fn handle_get_project_upload(
    State(app): State<AppState>,
    Path((slug, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Some(deny) = reject_unknown_project(&app, &slug) {
        return deny;
    }
    let host = project_host(&app, &slug);
    if host != "local" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!(
                    "project `{slug}` runs on remote host `{host}` — attachments are not yet \
                     supported for remote projects"
                )
            })),
        )
            .into_response();
    }

    let project_dir = app.paths.project_dir(&slug);
    let candidate = patele_im::transport::project_uploads_dir(&project_dir).join(&name);
    let path = match canonical_project_upload(&project_dir, &candidate) {
        Ok(path) => path,
        Err(UploadPathError::OutsideUploads) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid upload path"})),
            )
                .into_response();
        }
        Err(UploadPathError::NotFound) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "attachment not found"})),
            )
                .into_response();
        }
    };

    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    crate::routes::media::serve_file(
        &path,
        crate::routes::media::inline_media_content_type(&path),
        range,
        "private, max-age=3600",
    )
    .await
}
