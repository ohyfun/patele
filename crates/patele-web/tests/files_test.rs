use std::net::SocketAddr;

use patele_core::{PatelePaths, ProjectState};
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
use tempfile::TempDir;

const TOKEN: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const PREVIEW_USER: &str = "previewer";
const PREVIEW_PASSWORD: &str = "preview-pass-1";

/// Log in through the real account endpoint; returns the `Cookie` header value.
async fn login_cookie(client: &reqwest::Client, addr: &std::net::SocketAddr) -> String {
    let resp = client
        .post(format!("http://{addr}/api/v1/auth/login"))
        .json(&json!({"username": PREVIEW_USER, "password": PREVIEW_PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "preview test login must succeed");
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("a session cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn markdown_preview_renders_documents_and_links_without_executing_html() {
    let (_tmp, paths, addr, client) = fixture().await;
    std::fs::write(paths.project_dir("demo").join("web/README.md"), "# Markdown document\n\n| Name | Value |\n| --- | --- |\n| hello | world |\n\n- [x] finished\n\n```rust\nfn main() {}\n```\n\n![dot](assets/dot.svg)\n\n[Next](next.markdown)\n\n<script>parent.document.body.textContent='unsafe'</script>\n\n[bad](javascript:alert(1))").unwrap();
    std::fs::write(
        paths.project_dir("demo").join("web/next.markdown"),
        "# Next document",
    )
    .unwrap();
    let response = client
        .post(format!("http://{addr}/api/v1/projects/demo/files/preview"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .json(&json!({"path":"web/README.md"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "Markdown must share the preview flow"
    );
    let link: Value = response.json().await.unwrap();
    let url = link["url"].as_str().unwrap();
    let response = client
        .get(format!("http://{addr}{url}"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert!(!response.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("allow-scripts"));
    let html = response.text().await.unwrap();
    assert!(html.contains("<h1") && html.contains("Markdown document"));
    assert!(html.contains("<table>") && html.contains("type=\"checkbox\""));
    assert!(html.contains("language-rust") && html.contains("assets/dot.svg"));
    assert!(!html.contains("<script>") && !html.contains("href=\"javascript:"));
    let next = client
        .get(format!(
            "http://{addr}{}",
            url.replace("README.md", "next.markdown")
        ))
        .bearer_auth(format!("patele:{TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(next.status(), 200);
    assert!(next.text().await.unwrap().contains("Next document"));
}

#[tokio::test]
async fn ownership_changes_revoke_previews_and_remote_projects_never_read_local_files() {
    use patele_core::{
        config::{self, PateleConfig, ProjectEntry},
        tenants::TenantRegistry,
    };
    let (_tmp, paths, addr, client) = fixture().await;
    let mut registry = TenantRegistry::default();
    let alice = registry.add("alice");
    let alice_token = alice.web_token.clone();
    registry.save(&paths.users_dir()).unwrap();
    let root = format!("http://{addr}/api/v1/projects/demo");
    assert_eq!(
        client
            .get(format!("{root}/files"))
            .bearer_auth(format!("patele:{alice_token}"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    // A tenant's workspace must live under <workspace_root>/<username>/.
    let old_root = paths.project_dir("demo");
    let new_root = paths.workspace_root().join("alice").join("demo");
    std::fs::create_dir_all(new_root.parent().unwrap()).unwrap();
    std::fs::rename(&old_root, &new_root).unwrap();
    patele_core::config::upsert_project(
        &paths.root,
        patele_core::config::ProjectEntry {
            slug: "demo".into(),
            path: new_root.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    let state_path = patele_core::PatelePaths::project_state_in(&new_root);
    let mut state = ProjectState::load(&state_path).unwrap();
    state.owner = Some(format!("user:{}", alice.id));
    state.save(&state_path).unwrap();
    let preview: Value = client
        .post(format!("{root}/files/preview"))
        .bearer_auth(format!("patele:{alice_token}"))
        .json(&json!({"path":"web/index.html"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!("http://{addr}{}", preview["url"].as_str().unwrap());
    assert_eq!(
        client
            .get(&url)
            .bearer_auth(format!("patele:{alice_token}"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    state.owner = Some("user:web-api".into());
    state.save(&state_path).unwrap();
    assert_eq!(
        client
            .get(url)
            .bearer_auth(format!("patele:{alice_token}"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    // Restore demo to the legacy projects_root location for the remote/config
    // failure checks below (which exercise project_root's catalog fallback).
    patele_core::config::remove_project(&paths.root, "demo").unwrap();
    std::fs::rename(&new_root, &old_root).unwrap();
    let config = PateleConfig {
        projects: vec![ProjectEntry {
            slug: "demo".into(),
            path: paths.project_dir("demo"),
            host: "satellite".into(),
            remote_slug: Some("demo".into()),
            remote_path: None,
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        }],
        ..Default::default()
    };
    config::save(&paths.root, &config).unwrap();
    assert_eq!(
        client
            .get(format!("{root}/file?path=web/index.html"))
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap()
            .status(),
        501
    );
    std::fs::write(config::config_path(&paths.root), "projects: [not valid").unwrap();
    assert_eq!(
        client
            .get(format!("{root}/files"))
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
}

async fn fixture() -> (TempDir, PatelePaths, SocketAddr, reqwest::Client) {
    let tmp = TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    for slug in ["demo", "other"] {
        ProjectState::initial(slug.to_string())
            .save(&paths.project_state(slug))
            .unwrap();
    }
    let root = paths.project_dir("demo");
    std::fs::create_dir_all(root.join("web/assets")).unwrap();
    std::fs::write(root.join("web/index.html"), "<link rel=stylesheet href=assets/style.css><h1>Hello</h1><img alt=dot src=assets/dot.svg><script type=module src=assets/app.js></script>").unwrap();
    std::fs::write(root.join("web/assets/style.css"), "h1 { color: red }").unwrap();
    std::fs::write(
        root.join("web/assets/app.js"),
        "import { loaded } from './helper.js'; document.body.dataset.loaded = loaded",
    )
    .unwrap();
    std::fs::write(
        root.join("web/assets/helper.js"),
        "export const loaded = 'yes'",
    )
    .unwrap();
    std::fs::write(root.join("web/assets/dot.svg"), "<svg xmlns='http://www.w3.org/2000/svg' width='3' height='3'><rect width='3' height='3' fill='red'/></svg>").unwrap();
    std::fs::write(root.join(".env"), "PRIVATE_TOKEN=secret").unwrap();
    std::fs::create_dir(root.join("node_modules")).unwrap();
    std::fs::write(root.join("node_modules/huge.js"), "ignored").unwrap();
    std::fs::write(root.join("binary.bin"), b"a\0b").unwrap();
    std::fs::write(root.join("web/private.rs"), "server-only source").unwrap();
    std::fs::write(root.join("web/README.md"), "# Markdown document\n\n[Section](#details)\n\n| Name | Value |\n| --- | --- |\n| hello | world |\n\n- [x] finished\n\n```rust\nfn main() {}\n```\n\n![dot](assets/dot.svg)\n\n[Next](next.markdown)\n\n## Details\n\n<script>parent.document.body.textContent='unsafe'</script>").unwrap();
    std::fs::write(root.join("web/next.markdown"), "# Next document").unwrap();
    std::fs::write(root.join("outside.html"), "outside preview directory").unwrap();
    std::fs::write(root.join("large.txt"), vec![b'a'; 2 * 1024 * 1024 + 1]).unwrap();
    // A real account for the browser preview tests: the preview document is
    // gated by the ordinary session cookie (only a sandboxed iframe's
    // subresources may present the preview ticket itself).
    let mut registry = patele_core::tenants::TenantRegistry::default();
    let previewer = registry.add("previewer");
    registry.set_role(&previewer.id, patele_core::tenants::UserRole::Admin);
    registry.set_password(
        &previewer.id,
        Some(patele_web::accounts::hash_password(PREVIEW_PASSWORD).unwrap()),
        false,
    );
    registry.save(&paths.users_dir()).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(AppState::with_auth(
        paths.clone(),
        AuthState::enabled(TOKEN.into()),
    ));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        tmp,
        paths,
        addr,
        reqwest::Client::builder().no_proxy().build().unwrap(),
    )
}

#[tokio::test]
async fn bounded_read_only_files_hide_internal_paths_and_reject_escapes() {
    let (_tmp, paths, addr, client) = fixture().await;
    let base = format!("http://{addr}/api/v1/projects/demo");
    assert_eq!(
        client
            .get(format!("{base}/files"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let response: Value = client
        .get(format!("{base}/files"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names = response["paths"].as_array().unwrap();
    assert!(names.contains(&json!("web/index.html")));
    assert!(!names.iter().any(|p| p.as_str().unwrap().contains(".env")
        || p.as_str().unwrap().contains("node_modules")
        || p.as_str().unwrap().contains(".patele")));
    for (path, status) in [
        ("web/index.html", 200),
        ("../secret", 403),
        (".env", 403),
        ("node_modules/huge.js", 403),
        ("large.txt", 413),
    ] {
        let response = client
            .get(format!("{base}/file"))
            .query(&[("path", path)])
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
    }
    let binary: Value = client
        .get(format!("{base}/file?path=binary.bin"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(binary["binary"], true);
    assert!(binary["content"].is_null());
    #[cfg(unix)]
    {
        nix::unistd::mkfifo(
            &paths.project_dir("demo").join("pipe.txt"),
            nix::sys::stat::Mode::S_IRUSR,
        )
        .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .get(format!("{base}/file?path=pipe.txt"))
                .bearer_auth(format!("patele:{TOKEN}"))
                .send(),
        )
        .await
        .expect("FIFO must not hang")
        .unwrap();
        assert_eq!(response.status(), 404);
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/passwd", paths.project_dir("demo").join("escape.txt"))
            .unwrap();
        assert_eq!(
            client
                .get(format!("{base}/file?path=escape.txt"))
                .bearer_auth(format!("patele:{TOKEN}"))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Chromium integration: make test-files-browser"]
async fn preview_runs_relative_modules_and_css_inside_an_opaque_browser_sandbox() {
    let (_tmp, _paths, addr, client) = fixture().await;
    let link: Value = client
        .post(format!("http://{addr}/api/v1/projects/demo/files/preview"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .json(&json!({"path":"web/index.html"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/tests/file-preview-browser.mjs");
    let markdown: Value = client
        .post(format!("http://{addr}/api/v1/projects/demo/files/preview"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .json(&json!({"path":"web/README.md"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let status = tokio::process::Command::new("node")
        .arg(script)
        .arg(format!("http://{addr}"))
        .arg(link["url"].as_str().unwrap())
        .arg(markdown["url"].as_str().unwrap())
        .arg(PREVIEW_USER)
        .arg(PREVIEW_PASSWORD)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "Chromium preview verification failed");
}

#[tokio::test]
async fn preview_document_requires_login_and_tickets_stay_scoped() {
    let (_tmp, _paths, addr, client) = fixture().await;
    let base = format!("http://{addr}");
    let cookie = login_cookie(&client, &addr).await;
    let link: Value = client
        .post(format!("{base}/api/v1/projects/demo/files/preview"))
        .header("cookie", &cookie)
        .json(&json!({"path":"web/index.html"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = link["url"].as_str().unwrap();

    // The preview DOCUMENT is a private resource: a pasted URL without a
    // session is 401, not a public page.
    assert_eq!(
        client
            .get(format!("{base}{url}"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    // A logged-in caller renders it through the normal session gate.
    let response = client
        .get(format!("{base}{url}"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let csp = response.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(csp.contains("sandbox allow-scripts"));
    assert!(!csp.contains("allow-same-origin"));
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    assert_eq!(response.headers()["cache-control"], "no-store");

    // A sandboxed iframe's relative assets present the ticket (no cookies)
    // plus browser Fetch Metadata; a bare curl with the path is refused.
    let asset = url.replace("index.html", "assets/app.js");
    assert_eq!(
        client
            .get(format!("{base}{asset}"))
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "without Fetch Metadata the ticket is not a public capability"
    );
    let response = client
        .get(format!("{base}{asset}"))
        .header("SEC-FETCH-DEST", "script")
        .header("SEC-FETCH-SITE", "cross-site")
        .header("Origin", "null")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    assert!(response.text().await.unwrap().contains("dataset.loaded"));

    let wrong_project = url.replace("/projects/demo/", "/projects/other/");
    let wrong_status = client
        .get(format!("{base}{wrong_project}"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .status();
    assert!(
        wrong_status == 401 || wrong_status == 404,
        "a ticket only addresses its own project (got {wrong_status})"
    );
    let private = url.replace("web/index.html", ".env");
    assert_eq!(
        client
            .get(format!("{base}{private}"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    for path in [
        url.replace("web/index.html", "outside.html"),
        url.replace("index.html", "private.rs"),
        url.replace("index.html", "README.md"),
    ] {
        assert_eq!(
            client
                .get(format!("{base}{path}"))
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
    }
    assert_eq!(
        client
            .get(format!(
                "{base}/api/v1/projects/demo/files/preview/bad/web/index.html"
            ))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}

#[tokio::test]
async fn files_dir_query_lists_subdirectories_and_enforces_containment() {
    let (_tmp, paths, addr, client) = fixture().await;
    let base = format!("http://{addr}/api/v1/projects/demo");

    // Listing a specific subdirectory (with or without trailing slash) returns
    // only that subtree's project-relative entries.
    for dir in ["web", "web/", "web/assets"] {
        let resp = client
            .get(format!("{base}/files"))
            .query(&[("dir", dir)])
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "dir={dir}");
        let body: Value = resp.json().await.unwrap();
        let names = body["paths"].as_array().unwrap();
        assert!(body["unloaded_dirs"].as_array().unwrap().is_empty());
        assert_eq!(body["truncated"], false);
        if dir.starts_with("web/assets") {
            assert!(names.contains(&json!("web/assets/style.css")));
            assert!(!names.contains(&json!("web/index.html")));
        } else {
            assert!(names.contains(&json!("web/index.html")));
            assert!(names.contains(&json!("web/assets/style.css")));
            assert!(!names.contains(&json!("outside.html")));
        }
    }

    // Security & invalid-target checks on `?dir=...`.
    for (dir, expected) in [
        ("../other", 403),
        ("/etc", 403),
        ("/", 403),
        ("node_modules", 403),
        (".patele", 403),
        ("does-not-exist", 404),
        ("web/index.html", 404),
    ] {
        let resp = client
            .get(format!("{base}/files"))
            .query(&[("dir", dir)])
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "dir={dir}");
    }

    // Symlink escape inside `?dir=...` is forbidden.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "nope").unwrap();
        std::os::unix::fs::symlink(outside.path(), paths.project_dir("demo").join("escape_dir"))
            .unwrap();
        let resp = client
            .get(format!("{base}/files"))
            .query(&[("dir", "escape_dir")])
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }
}

/// Regression: a project created before the patele rename only has
/// `.patelebot/state.json`. Project listing/ACL/files read `.patele/state.json`,
/// so the Files view used to 404 with "Project not found". The canonical path
/// resolver adopts the legacy state lazily (and daemon start migrates all).
#[tokio::test]
async fn legacy_patelebot_project_state_is_adopted_for_files_and_project_listing() {
    let tmp = TempDir::new().unwrap();
    let paths = PatelePaths {
        root: tmp.path().join("home"),
        projects_root: tmp.path().join("projects"),
    };
    let project_dir = tmp.path().join("workspace").join("pitest");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(project_dir.join("hello.txt"), "hello").unwrap();
    let legacy_state = project_dir.join(".patelebot").join("state.json");
    ProjectState::initial("pitest".to_string())
        .save(&legacy_state)
        .unwrap();
    patele_core::config::upsert_project(
        &paths.root,
        patele_core::config::ProjectEntry {
            slug: "pitest".into(),
            path: project_dir.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(AppState::with_auth(paths.clone(), AuthState::disabled()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let files = client
        .get(format!("http://{addr}/api/v1/projects/pitest/files"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        files.status(),
        200,
        "Files endpoint must work after adoption"
    );
    let body: Value = files.json().await.unwrap();
    assert!(
        body["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "hello.txt"),
        "{body}"
    );
    assert!(
        project_dir.join(".patele").join("state.json").is_file(),
        "canonical state.json is materialized"
    );
    assert!(legacy_state.is_file(), "legacy state is left untouched");

    let rows: Value = client
        .get(format!("http://{addr}/api/v1/projects"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pitest = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "pitest")
        .unwrap_or_else(|| panic!("pitest must be listed after adoption: {rows}"));
    assert_eq!(pitest["broken"], false, "{pitest}");
}

#[tokio::test]
async fn media_previews_render_images_svg_and_seekable_audio_video() {
    let (_tmp, paths, addr, client) = fixture().await;
    let root = paths.project_dir("demo");
    std::fs::write(
        root.join("web/assets/shape.svg"),
        "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'><circle cx='4' cy='4' r='4'/></svg>",
    )
    .unwrap();
    std::fs::write(root.join("web/assets/pic.png"), b"png-bytes").unwrap();
    std::fs::write(root.join("web/assets/clip.mp4"), b"0123456789").unwrap();
    std::fs::write(root.join("web/assets/voice.mp3"), b"mp3-bytes").unwrap();
    let mint = |path: &'static str| {
        let client = client.clone();
        async move {
            let response = client
                .post(format!("http://{addr}/api/v1/projects/demo/files/preview"))
                .bearer_auth(format!("patele:{TOKEN}"))
                .json(&json!({"path": path}))
                .send()
                .await
                .unwrap();
            (response.status(), response.json::<Value>().await.unwrap())
        }
    };
    for (path, content_type) in [
        ("web/assets/shape.svg", "image/svg+xml"),
        ("web/assets/pic.png", "image/png"),
        ("web/assets/clip.mp4", "video/mp4"),
        ("web/assets/voice.mp3", "audio/mpeg"),
    ] {
        let (status, link) = mint(path).await;
        assert_eq!(status, 200, "{path}");
        let url = format!("http://{addr}{}", link["url"].as_str().unwrap());
        let response = client
            .get(&url)
            .bearer_auth(format!("patele:{TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(
            response.headers()["content-type"].to_str().unwrap(),
            content_type,
            "{path}"
        );
        assert!(
            response.headers().get("content-disposition").is_none(),
            "{path}"
        );
        if path.ends_with(".svg") {
            let csp = response.headers()["content-security-policy"]
                .to_str()
                .unwrap();
            assert!(
                csp.contains("sandbox") && csp.contains("default-src 'none'"),
                "{csp}"
            );
            assert!(!csp.contains("allow-scripts"), "{csp}");
        }
    }

    let (status, _) = mint("web/private.rs").await;
    assert_eq!(status, 404, "non-media source never gets a media preview");

    let (_, link) = mint("web/assets/clip.mp4").await;
    let ranged = client
        .get(format!("http://{addr}{}", link["url"].as_str().unwrap()))
        .bearer_auth(format!("patele:{TOKEN}"))
        .header("range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.headers()["content-range"], "bytes 2-5/10");
    assert_eq!(ranged.headers()["content-length"], "4");
    assert_eq!(ranged.bytes().await.unwrap().as_ref(), b"2345");
}
