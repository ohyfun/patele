//! Inline media classification + HTTP `Range` file serving.
//!
//! Two callers share this: the authenticated project-upload route
//! (`GET /api/v1/projects/{slug}/uploads/{name}` — the chat transcript's
//! `<img>` / `<audio>` / `<video>` sources) and the public share media route
//! (`GET /share/{id}/media/{name}`). Both need the same allowlist of browser-
//! safe media types and the same single-range byte serving so audio/video can
//! play and seek (`Accept-Ranges` / `206 Partial Content`).
//!
//! Safety: only an explicit extension allowlist is served inline (images
//! including SVG + audio + video). HTML and every other type stay downloads
//! (`application/octet-stream` + `Content-Disposition: attachment`), paired
//! with `X-Content-Type-Options: nosniff`. SVG responses additionally carry a
//! sandbox CSP (`default-src 'none'`) so opening one directly can never run
//! scripts or navigate the console origin.

use std::io::SeekFrom;
use std::path::Path;

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

/// Content type for files a browser may safely render inline (`<img>`,
/// `<audio>`, `<video>`). `None` ⇒ serve as an opaque download.
pub fn inline_media_content_type(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        // images (SVG is sandboxed by CSP in `serve_file`)
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        // audio
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" | "oga" => Some("audio/ogg"),
        "m4a" => Some("audio/mp4"),
        "aac" => Some("audio/aac"),
        "flac" => Some("audio/flac"),
        "opus" => Some("audio/ogg"),
        "weba" => Some("audio/webm"),
        // video
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "ogv" => Some("video/ogg"),
        "mov" => Some("video/quicktime"),
        _ => None,
    }
}

/// One satisfiable byte range (`start..=end`, inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

/// Parse a single-range `Range` header against a file of `len` bytes.
///
/// - `None` — no/unsupported header syntax: ignore it and serve the whole file.
/// - `Some(Err(()))` — syntactically a range but unsatisfiable → `416`.
pub fn parse_range(header_value: &str, len: u64) -> Option<Result<ByteRange, ()>> {
    let digits = header_value
        .trim()
        .strip_prefix("bytes=")?
        .split(',')
        .next()?
        .trim();
    let (start_raw, end_raw) = digits.split_once('-')?;
    if len == 0 {
        return Some(Err(()));
    }
    if start_raw.trim().is_empty() {
        // Suffix range: last N bytes.
        let n: u64 = end_raw.trim().parse().ok()?;
        if n == 0 {
            return Some(Err(()));
        }
        let start = len.saturating_sub(n);
        return Some(Ok(ByteRange {
            start,
            end: len - 1,
        }));
    }
    let start: u64 = start_raw.trim().parse().ok()?;
    if start >= len {
        return Some(Err(()));
    }
    let end = if end_raw.trim().is_empty() {
        len - 1
    } else {
        let requested: u64 = end_raw.trim().parse().ok()?;
        requested.min(len - 1)
    };
    if end < start {
        return Some(Err(()));
    }
    Some(Ok(ByteRange { start, end }))
}

/// Stream `path` with `Content-Type` from [`inline_media_content_type`] (or an
/// opaque `attachment` download), honoring a single HTTP `Range` request.
/// `cache_control` is the `Cache-Control` value the caller wants.
pub async fn serve_file(
    path: &Path,
    content_type: Option<&'static str>,
    range: Option<&str>,
    cache_control: &'static str,
) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "unreadable").into_response(),
    };

    let mut headers = vec![
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
        (header::CACHE_CONTROL, cache_control.to_string()),
    ];
    match content_type {
        Some(content_type) => {
            headers.push((header::CONTENT_TYPE, content_type.to_string()));
            if content_type == "image/svg+xml" {
                headers.push((
                    header::CONTENT_SECURITY_POLICY,
                    "sandbox; default-src 'none'; style-src 'unsafe-inline'".to_string(),
                ));
            }
        }
        None => {
            headers.push((header::CONTENT_TYPE, "application/octet-stream".to_string()));
            headers.push((header::CONTENT_DISPOSITION, "attachment".to_string()));
        }
    }

    let parsed = range.and_then(|value| parse_range(value, len));
    let (status, start, count, content_range) = match parsed {
        Some(Ok(range)) => {
            let count = range.end - range.start + 1;
            (
                StatusCode::PARTIAL_CONTENT,
                range.start,
                count,
                Some(format!("bytes {}-{}/{}", range.start, range.end, len)),
            )
        }
        Some(Err(())) => {
            let mut response = (StatusCode::RANGE_NOT_SATISFIABLE, "").into_response();
            let h = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                h.insert(header::CONTENT_RANGE, v);
            }
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return response;
        }
        None => (StatusCode::OK, 0, len, None),
    };

    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "unreadable").into_response();
    }
    let body = Body::from_stream(ReaderStream::new(file.take(count)));
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let h = response.headers_mut();
    for (name, value) in headers {
        if let Ok(v) = HeaderValue::from_str(&value) {
            h.insert(name, v);
        }
    }
    if let Ok(v) = HeaderValue::from_str(&count.to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }
    if let Some(content_range) = content_range {
        if let Ok(v) = HeaderValue::from_str(&content_range) {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_covers_images_audio_and_video_but_not_active_content() {
        assert_eq!(
            inline_media_content_type(Path::new("a.png")),
            Some("image/png")
        );
        assert_eq!(
            inline_media_content_type(Path::new("clip.MP4")),
            Some("video/mp4")
        );
        assert_eq!(
            inline_media_content_type(Path::new("voice.mp3")),
            Some("audio/mpeg")
        );
        assert_eq!(
            inline_media_content_type(Path::new("song.m4a")),
            Some("audio/mp4")
        );
        assert_eq!(
            inline_media_content_type(Path::new("demo.webm")),
            Some("video/webm")
        );
        assert_eq!(
            inline_media_content_type(Path::new("x.SVG")),
            Some("image/svg+xml")
        );
        // Active / unknown types never render inline.
        assert_eq!(inline_media_content_type(Path::new("x.html")), None);
        assert_eq!(inline_media_content_type(Path::new("x.exe")), None);
        assert_eq!(inline_media_content_type(Path::new("noext")), None);
    }

    #[test]
    fn ranges_parse_closed_open_and_suffix_forms() {
        assert_eq!(
            parse_range("bytes=0-99", 1000),
            Some(Ok(ByteRange { start: 0, end: 99 }))
        );
        assert_eq!(
            parse_range("bytes=900-", 1000),
            Some(Ok(ByteRange {
                start: 900,
                end: 999
            }))
        );
        assert_eq!(
            parse_range("bytes=-100", 1000),
            Some(Ok(ByteRange {
                start: 900,
                end: 999
            }))
        );
        assert_eq!(
            parse_range("bytes=-5000", 1000),
            Some(Ok(ByteRange { start: 0, end: 999 }))
        );
        // End past EOF clamps.
        assert_eq!(
            parse_range("bytes=990-5000", 1000),
            Some(Ok(ByteRange {
                start: 990,
                end: 999
            }))
        );
        // Multi-range: first range only.
        assert_eq!(
            parse_range("bytes=0-9, 20-29", 1000),
            Some(Ok(ByteRange { start: 0, end: 9 }))
        );
    }

    #[test]
    fn unsatisfiable_ranges_report_416_and_garbage_is_ignored() {
        assert_eq!(parse_range("bytes=1000-", 1000), Some(Err(())));
        assert_eq!(parse_range("bytes=500-400", 1000), Some(Err(())));
        assert_eq!(parse_range("bytes=-0", 1000), Some(Err(())));
        assert_eq!(parse_range("bytes=0-0", 0), Some(Err(())));
        // Not a bytes range → ignore and serve the whole file.
        assert_eq!(parse_range("items=0-5", 1000), None);
        assert_eq!(parse_range("bytes=abc-def", 1000), None);
        assert_eq!(parse_range("bytes=0", 1000), None);
    }

    #[tokio::test]
    async fn serves_full_file_and_partial_content_with_range() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("clip.mp4");
        std::fs::write(&path, b"0123456789").unwrap();

        let whole = serve_file(&path, inline_media_content_type(&path), None, "no-store").await;
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(whole.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(whole.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(whole.headers()[header::CONTENT_LENGTH], "10");
        let body = axum::body::to_bytes(whole.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"0123456789");

        let partial = serve_file(
            &path,
            inline_media_content_type(&path),
            Some("bytes=2-5"),
            "no-store",
        )
        .await;
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(partial.headers()[header::CONTENT_LENGTH], "4");
        let body = axum::body::to_bytes(partial.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"2345");

        let bad = serve_file(
            &path,
            inline_media_content_type(&path),
            Some("bytes=50-60"),
            "no-store",
        )
        .await;
        assert_eq!(bad.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(bad.headers()[header::CONTENT_RANGE], "bytes */10");

        let svg_path = tmp.path().join("vector.svg");
        std::fs::write(&svg_path, b"<svg onload=\"alert(1)\"></svg>").unwrap();
        let svg = serve_file(
            &svg_path,
            inline_media_content_type(&svg_path),
            None,
            "no-store",
        )
        .await;
        assert_eq!(svg.status(), StatusCode::OK);
        assert_eq!(svg.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert!(svg.headers().get(header::CONTENT_DISPOSITION).is_none());
        let csp = svg.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(
            csp.contains("sandbox") && csp.contains("default-src 'none'"),
            "{csp}"
        );
        assert!(!csp.contains("allow-scripts"), "{csp}");

        // Unknown types stay an opaque download (attachment + octet-stream).
        let plain = tmp.path().join("notes.txt");
        std::fs::write(&plain, b"hi").unwrap();
        let resp = serve_file(&plain, inline_media_content_type(&plain), None, "no-store").await;
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(resp.headers()[header::CONTENT_DISPOSITION], "attachment");
    }
}
