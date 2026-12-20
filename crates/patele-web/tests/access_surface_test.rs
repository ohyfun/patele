//! Unauthenticated surface audit: with auth enabled, ONLY the share pages, the
//! login form shell (static SPA/PWA files), the auth exchange, and a bare
//! liveness probe are reachable without a credential. Every API, preview,
//! media, WebSocket, hook and MCP resource must answer 401.

use std::net::SocketAddr;

use patele_core::{PatelePaths, ProjectState};
use patele_harness::execution::turns_mirror::{
    append_turn, AttachmentRef, AttachmentRefKind, TurnRecord,
};
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
        projects_root: root.join("projects"),
    }
}

async fn spawn(state: AppState) -> SocketAddr {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost,::1");
    std::env::set_var("no_proxy", "127.0.0.1,localhost,::1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn every_private_resource_requires_login_while_share_and_shell_stay_public() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.secrets_dir()).unwrap();
    std::fs::write(paths.web_token_path(), TOKEN).unwrap();
    let demo = paths.project_dir("demo");
    std::fs::create_dir_all(patele_im::transport::project_uploads_dir(&demo)).unwrap();
    std::fs::write(
        patele_im::transport::project_uploads_dir(&demo).join("pic.png"),
        b"\x89PNG",
    )
    .unwrap();
    ProjectState::initial("demo".into())
        .save(&paths.project_state("demo"))
        .unwrap();
    let state = AppState::with_auth(
        paths.clone(),
        AuthState::enabled_at(TOKEN.into(), paths.secrets_dir().join("sessions.json")),
    );
    let addr = spawn(state).await;
    let base = format!("http://{addr}");
    let c = client();

    // Every non-public resource surface: no credential -> 401, never content.
    for path in [
        "/api/v1/projects",
        "/api/v1/projects/demo",
        "/api/v1/projects/demo/files?path=secret.txt",
        "/api/v1/projects/demo/file?path=secret.txt",
        "/api/v1/projects/demo/uploads/pic.png",
        "/api/v1/projects/demo/files/preview/abc123/web/index.html",
        "/api/v1/projects/demo/flow-runs",
        "/api/v1/projects/demo/roles",
        "/api/v1/sessions",
        "/api/v1/sessions/s1/events",
        "/api/v1/models",
        "/api/v1/status",
        "/api/v1/users",
        "/api/v1/hosts",
        "/api/v1/capabilities",
        "/api/v1/enroll",
        "/api/v1/skills",
        "/api/v1/openapi.json",
        "/api/docs",
        "/api/docs/scalar-standalone.js",
        "/api/v1/auth/me",
        "/api/v1/auth/token",
        "/api/v1/me",
        "/api/v1/im/telegram",
        "/api/demo/pause",
        "/internal/hook/example/action",
        "/ws/chat",
        "/ws/demo/pty",
    ] {
        let resp = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 401, "unauthenticated GET {path} must be 401");
        let body = resp.text().await.unwrap();
        assert!(
            !body.contains("PNG") && !body.contains("secret"),
            "no resource body may leak for {path}: {body}"
        );
    }

    for (method, path) in [
        (reqwest::Method::POST, "/api/v1/projects"),
        (reqwest::Method::POST, "/api/v1/sessions"),
        (reqwest::Method::DELETE, "/api/v1/sessions/s1"),
        (reqwest::Method::POST, "/api/v1/sessions/s1/share"),
        (reqwest::Method::POST, "/api/v1/users"),
        (reqwest::Method::POST, "/api/v1/projects/demo/files/preview"),
    ] {
        let resp = c
            .request(method.clone(), format!("{base}{path}"))
            .json(&serde_json::json!({"path":"web/index.html"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            401,
            "unauthenticated {method} {path} must be 401"
        );
    }

    // MCP self-gates with its own bearer contract.
    let mcp = c
        .post(format!("{base}/mcp"))
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp.status(), 401, "/mcp must reject anonymous callers");

    // A preview ticket alone is not a public capability: a plain request is
    // 401 even when it carries a ticket (Fetch Metadata is required AND the
    // document requires the logged-in owner).
    let ticket_asset = c
        .get(format!(
            "{base}/api/v1/projects/demo/files/preview/abc123/assets/app.js"
        ))
        .header("SEC-FETCH-DEST", "script")
        .header("SEC-FETCH-SITE", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(
        ticket_asset.status(),
        401,
        "bogus ticket must not authenticate"
    );

    // Share page is the one public resource surface: unknown id = public 404.
    let share = c.get(format!("{base}/share/zzzzzz")).send().await.unwrap();
    assert_eq!(share.status(), 404, "share route is public (no 401)");
    let share_media = c
        .get(format!("{base}/share/zzzzzz/media/pic.png"))
        .send()
        .await
        .unwrap();
    assert_eq!(share_media.status(), 404);

    // …and a real share stays readable anonymously even with auth enabled.
    append_turn(
        &demo,
        "s1",
        &TurnRecord {
            turn_id: "s1-1".into(),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: String::new(),
            user: "shared question".into(),
            assistant: "shared answer".into(),
            conclusion: None,
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: vec![AttachmentRef {
                id: "pic.png".into(),
                name: "pic.png".into(),
                kind: AttachmentRefKind::Image,
                size: 4,
            }],
            outcome: None,
            error_kind: None,
            error: None,
        },
    )
    .unwrap();
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(
        paths.state_dir().join("shares.json"),
        serde_json::to_vec(&serde_json::json!({
            "shares": {
                "abc235": {
                    "id": "abc235",
                    "sid": "s1",
                    "project_dir": demo.to_string_lossy(),
                    "title": "shared chat",
                    "created_at": "2026-12-20T00:00:00Z",
                    "created_by": "admin"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let shared = c.get(format!("{base}/share/abc235")).send().await.unwrap();
    assert_eq!(
        shared.status(),
        200,
        "an active share is readable anonymously"
    );
    let body = shared.text().await.unwrap();
    assert!(body.contains("shared question") && body.contains("shared answer"));
    let media = c
        .get(format!("{base}/share/abc235/media/pic.png"))
        .send()
        .await
        .unwrap();
    assert_eq!(media.status(), 200, "referenced share media is public");
    assert_eq!(media.headers()["cache-control"], "no-store");
    assert_eq!(media.bytes().await.unwrap().as_ref(), b"\x89PNG");

    // Anonymous liveness tells nothing beyond "up".
    let health = c.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body, serde_json::json!({"status": "ok"}));

    // Logged-in / API-token callers see the full daemon identity.
    let health = c
        .get(format!("{base}/health"))
        .bearer_auth(format!("patele:{TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert!(body["home"].as_str().is_some(), "{body}");
    assert!(body["version"].as_str().is_some(), "{body}");

    // The login form shell and PWA install files remain reachable anonymously.
    for path in [
        "/app/",
        "/manifest.json",
        "/sw.js",
        "/icon-192.png",
        "/favicon.ico",
    ] {
        let resp = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "{path} must stay public for login/PWA");
    }
}
