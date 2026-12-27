//! Public chat sharing integration tests: the authenticated share-management
//! endpoints (`GET/POST/DELETE /api/v1/sessions/{sid}/share`) and the
//! login-free reading page (`GET /share/{id}`).

use std::net::SocketAddr;
use std::sync::Arc;

use futures::stream::{self, BoxStream};
use patele_core::PatelePaths;
use patele_harness::execution::turns_mirror::{
    append_turn, AttachmentRef, AttachmentRefKind, ToolCallSummary, TurnRecord,
};
use patele_harness::{
    AgentSpecBrief, AgentVendor, Directive, DirectiveOutcome, ExecutionMode, HarnessAdapter,
    HarnessError, SpawnCtx, ThreadEvent, ThreadHandle, ThreadStatus, TurnId, TurnInput,
};
use patele_web::{router_with_state, AppState};
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
        projects_root: root.join("projects"),
    }
}

struct FakeAdapter {
    vendor: AgentVendor,
}

#[async_trait::async_trait]
impl HarnessAdapter for FakeAdapter {
    fn name(&self) -> &'static str {
        "web-test"
    }

    fn vendor(&self) -> AgentVendor {
        self.vendor
    }

    async fn start_thread(
        &self,
        _spec: &AgentSpecBrief,
        ctx: &SpawnCtx,
    ) -> Result<ThreadHandle, HarnessError> {
        Ok(ThreadHandle {
            vendor: self.vendor,
            mode: ExecutionMode::Chat,
            identity: format!("{}-{}", ctx.slug, ctx.sid),
            started_at: chrono::Utc::now(),
            raw_extras: serde_json::Value::Null,
        })
    }

    async fn submit_turn(
        &self,
        _h: &ThreadHandle,
        _input: TurnInput,
    ) -> Result<TurnId, HarnessError> {
        Ok(TurnId::new("turn-web-test"))
    }

    async fn submit_turn_routed(
        &self,
        h: &ThreadHandle,
        input: TurnInput,
        _routing: patele_harness::TurnRouting,
    ) -> Result<patele_harness::TurnSubmission, HarnessError> {
        self.submit_turn(h, input)
            .await
            .map(patele_harness::TurnSubmission::started)
    }

    async fn rebuild_tool_surface(
        &self,
        _h: &ThreadHandle,
    ) -> Result<patele_harness::ToolSurfaceRebuild, HarnessError> {
        Ok(patele_harness::ToolSurfaceRebuild::RespawnRequired {
            reason: "test double".to_string(),
        })
    }

    fn event_attachment(&self) -> patele_harness::EventAttachment {
        patele_harness::EventAttachment::OneShot
    }

    fn events(&self, _h: &ThreadHandle) -> BoxStream<'static, ThreadEvent> {
        Box::pin(stream::empty())
    }

    async fn resume_thread(&self, _persistent_id: &str) -> Result<ThreadHandle, HarnessError> {
        Err(HarnessError::NotImplemented {
            reason: "web-test".into(),
        })
    }

    async fn close_thread(&self, _h: &ThreadHandle) -> Result<(), HarnessError> {
        Ok(())
    }

    async fn handle_directive(
        &self,
        _h: &ThreadHandle,
        d: Directive,
    ) -> Result<DirectiveOutcome, HarnessError> {
        Ok(DirectiveOutcome::Done { receipt: d.name })
    }

    async fn thread_status(&self, _h: &ThreadHandle) -> Result<ThreadStatus, HarnessError> {
        Ok(ThreadStatus::default())
    }
}

async fn spawn_server(state: AppState) -> SocketAddr {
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

async fn new_session(client: &reqwest::Client, base: &str) -> String {
    client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string()
}

fn seed_turn(project_dir: &std::path::Path, sid: &str, user: &str, assistant: &str) {
    append_turn(
        project_dir,
        sid,
        &TurnRecord {
            turn_id: format!("{sid}-{}", user.len()),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: String::new(),
            user: user.into(),
            assistant: assistant.into(),
            conclusion: None,
            usage: serde_json::json!({"input_tokens": 42}),
            status: None,
            tool_calls: vec![ToolCallSummary {
                name: "bash".into(),
                summary: Some("TOOL_CALL_MUST_NOT_BE_SHARED".into()),
            }],
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: Some("ERROR_MUST_NOT_BE_SHARED".into()),
        },
    )
    .unwrap();
}

fn seed_attachment_turn(project_dir: &std::path::Path, sid: &str, attachments: Vec<AttachmentRef>) {
    append_turn(
        project_dir,
        sid,
        &TurnRecord {
            turn_id: format!("{sid}-att"),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: String::new(),
            user: "发我看看".into(),
            assistant: "好的，见附件".into(),
            conclusion: None,
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments,
            outcome: None,
            error_kind: None,
            error: None,
        },
    )
    .unwrap();
}

fn seed_text_turn(project_dir: &std::path::Path, sid: &str, user: &str, assistant: &str) {
    append_turn(
        project_dir,
        sid,
        &TurnRecord {
            turn_id: format!("{sid}-text-media"),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: chrono::Utc::now(),
            vendor: "pi".into(),
            role: String::new(),
            user: user.into(),
            assistant: assistant.into(),
            conclusion: None,
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn shared_page_serves_media_embedded_in_turn_text() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid = new_session(&client, &base).await;

    let uploads = patele_im::transport::project_uploads_dir(&project_dir);
    std::fs::create_dir_all(&uploads).unwrap();
    std::fs::write(uploads.join("1780-clip.mp4"), b"0123456789").unwrap();
    std::fs::write(uploads.join("1781-voice.mp3"), b"ID3-audio").unwrap();
    std::fs::write(uploads.join("1782-photo.png"), b"\x89PNG").unwrap();
    std::fs::write(uploads.join("secret.mp4"), b"SECRET").unwrap();
    seed_text_turn(
        &project_dir,
        &sid,
        &format!(
            "看看视频\n\n[attachment file_path=\"{}/1780-clip.mp4\"]",
            uploads.display()
        ),
        "![图](/api/v1/projects/demo/uploads/1782-photo.png)\n\n[语音](/api/v1/projects/demo/uploads/1781-voice.mp3)",
    );
    let shared: Value = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = shared["share_id"].as_str().unwrap().to_string();
    let html = client
        .get(format!("http://{addr}/share/{id}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains(&format!("<video controls playsinline preload=\"metadata\" src=\"/share/{id}/media/1780-clip.mp4\">")), "{html}");
    assert!(
        html.contains(&format!(
            "<audio controls preload=\"metadata\" src=\"/share/{id}/media/1781-voice.mp3\">"
        )),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            "<img loading=\"lazy\" src=\"/share/{id}/media/1782-photo.png\""
        )),
        "{html}"
    );
    assert!(!html.contains("[attachment"), "{html}");
    assert!(!html.contains("secret.mp4"), "{html}");

    let video = client
        .get(format!("http://{addr}/share/{id}/media/1780-clip.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(video.status(), 200);
    assert_eq!(video.headers().get("content-type").unwrap(), "video/mp4");
    assert_eq!(video.headers().get("accept-ranges").unwrap(), "bytes");
    assert_eq!(video.bytes().await.unwrap().as_ref(), b"0123456789");
    let secret = client
        .get(format!("http://{addr}/share/{id}/media/secret.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(secret.status(), 404);
}

#[tokio::test]
async fn shared_page_serves_media_with_range_and_only_referenced_files() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid = new_session(&client, &base).await;

    let uploads = patele_im::transport::project_uploads_dir(&project_dir);
    std::fs::create_dir_all(&uploads).unwrap();
    std::fs::write(uploads.join("clip.mp4"), b"0123456789").unwrap();
    std::fs::write(uploads.join("voice.mp3"), b"ID3-fake-audio").unwrap();
    std::fs::write(uploads.join("pic.png"), b"\x89PNG-fake").unwrap();
    // An upload the turn does NOT reference must stay private.
    std::fs::write(uploads.join("secret.png"), b"SECRET").unwrap();
    seed_attachment_turn(
        &project_dir,
        &sid,
        vec![
            AttachmentRef {
                id: "clip.mp4".into(),
                name: "clip.mp4".into(),
                kind: AttachmentRefKind::File,
                size: 10,
            },
            AttachmentRef {
                id: "voice.mp3".into(),
                name: "voice.mp3".into(),
                kind: AttachmentRefKind::File,
                size: 14,
            },
            AttachmentRef {
                id: "pic.png".into(),
                name: "pic.png".into(),
                kind: AttachmentRefKind::Image,
                size: 8,
            },
        ],
    );

    let shared: Value = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = shared["share_id"].as_str().unwrap().to_string();

    // The page embeds players / image and relaxes CSP just enough for them.
    let page = client
        .get(format!("http://{addr}/share/{id}"))
        .send()
        .await
        .unwrap();
    let csp = page
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("media-src 'self'"), "{csp}");
    assert!(csp.contains("img-src 'self'"), "{csp}");
    let html = page.text().await.unwrap();
    assert!(html.contains(&format!(
        "<video controls playsinline preload=\"metadata\" src=\"/share/{id}/media/clip.mp4\"></video>"
    )), "{html}");
    assert!(html.contains(&format!(
        "<audio controls preload=\"metadata\" src=\"/share/{id}/media/voice.mp3\"></audio>"
    )));
    assert!(html.contains(&format!(
        "<img loading=\"lazy\" src=\"/share/{id}/media/pic.png\""
    )));

    // Full media fetch: correct content type + range advertisement.
    let media = client
        .get(format!("http://{addr}/share/{id}/media/clip.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(media.status(), 200);
    assert_eq!(media.headers().get("content-type").unwrap(), "video/mp4");
    assert_eq!(media.headers().get("accept-ranges").unwrap(), "bytes");
    assert_eq!(media.bytes().await.unwrap().as_ref(), b"0123456789");

    let audio = client
        .get(format!("http://{addr}/share/{id}/media/voice.mp3"))
        .send()
        .await
        .unwrap();
    assert_eq!(audio.status(), 200);
    assert_eq!(audio.headers().get("content-type").unwrap(), "audio/mpeg");
    let img = client
        .get(format!("http://{addr}/share/{id}/media/pic.png"))
        .send()
        .await
        .unwrap();
    assert_eq!(img.headers().get("content-type").unwrap(), "image/png");

    // Range request (what <video> seeking sends): 206 + exact slice.
    let partial = client
        .get(format!("http://{addr}/share/{id}/media/clip.mp4"))
        .header("Range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(
        partial.headers().get("content-range").unwrap(),
        "bytes 2-5/10"
    );
    assert_eq!(partial.headers().get("content-length").unwrap(), "4");
    assert_eq!(partial.bytes().await.unwrap().as_ref(), b"2345");

    // Unsatisfiable range → 416.
    let bad = client
        .get(format!("http://{addr}/share/{id}/media/clip.mp4"))
        .header("Range", "bytes=50-60")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 416);

    // Unreferenced uploads and path tricks are not reachable through the share.
    for name in ["secret.png", "..%2F..%2Fmeta.json", "nope.mp4"] {
        let resp = client
            .get(format!("http://{addr}/share/{id}/media/{name}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "{name} must not be served");
    }

    // Revoking the share kills the media route too.
    client
        .delete(format!("{base}/sessions/{sid}/share"))
        .send()
        .await
        .unwrap();
    let gone = client
        .get(format!("http://{addr}/share/{id}/media/clip.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 404);
}

#[tokio::test]
async fn share_create_public_page_custom_id_and_revoke() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid = new_session(&client, &base).await;
    seed_turn(
        &project_dir,
        &sid,
        "帮我看看 <登录> bug",
        "已经定位到原因 & 修复方案",
    );

    // Before sharing: not shared.
    let body: Value = client
        .get(format!("{base}/sessions/{sid}/share"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["shared"], false, "{body}");
    assert!(body["share_id"].is_null());

    // Create the share (empty body = generated id).
    let resp = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["shared"], true, "{body}");
    let share_id = body["share_id"].as_str().unwrap().to_string();
    assert_eq!(share_id.len(), 6, "{share_id}");
    assert!(
        share_id
            .chars()
            .all(patele_web::routes::share::is_share_id_char),
        "generated id uses the safe alphabet: {share_id}"
    );
    assert_eq!(body["path"], format!("/share/{share_id}"));

    // The public page is reachable WITHOUT an account and shows the article
    // text only — no tool-call summary, no error text, no usage, no path.
    let page = client
        .get(format!("http://{addr}/share/{share_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 200);
    assert!(page
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    let html = page.text().await.unwrap();
    assert!(html.contains("帮我看看 &lt;登录&gt; bug"), "{html}");
    assert!(html.contains("已经定位到原因 &amp; 修复方案"), "{html}");
    assert!(!html.contains("TOOL_CALL_MUST_NOT_BE_SHARED"), "{html}");
    assert!(!html.contains("ERROR_MUST_NOT_BE_SHARED"), "{html}");
    assert!(!html.contains("input_tokens"), "{html}");
    assert!(!html.contains(&sid), "sid must not leak: {html}");
    assert!(
        !html.contains("projects/demo"),
        "path must not leak: {html}"
    );

    // Idempotent: posting again without an id keeps the same link.
    let again: Value = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["share_id"], share_id);

    // Custom id replaces the generated one; the old link stops working.
    let custom: Value = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({"share_id": "My23cd"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(custom["share_id"], "my23cd", "{custom}");
    assert_eq!(custom["path"], "/share/my23cd");
    let old = client
        .get(format!("http://{addr}/share/{share_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 404, "re-keyed share must drop the old id");
    let new_page = client
        .get(format!("http://{addr}/share/my23cd"))
        .send()
        .await
        .unwrap();
    assert_eq!(new_page.status(), 200);

    // Invalid custom id → 400 with a non-empty error.
    let bad = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({"share_id": "abc0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    let bad_body: Value = bad.json().await.unwrap();
    assert!(bad_body["error"].as_str().is_some_and(|e| !e.is_empty()));

    // Another session cannot take the same custom id → 409.
    let sid2 = new_session(&client, &base).await;
    let conflict = client
        .post(format!("{base}/sessions/{sid2}/share"))
        .json(&serde_json::json!({"share_id": "my23cd"}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);

    // Renaming the session refreshes the public page's title.
    let renamed = client
        .patch(format!("{base}/sessions/{sid}"))
        .json(&serde_json::json!({"title": "登录问题排查"}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 200);
    let page = client
        .get(format!("http://{addr}/share/my23cd"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("登录问题排查"), "{page}");

    // Revoke: the page 404s and the state reads back unshared.
    let deleted = client
        .delete(format!("{base}/sessions/{sid}/share"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let deleted_body: Value = deleted.json().await.unwrap();
    assert_eq!(deleted_body["removed"], true);
    let gone = client
        .get(format!("http://{addr}/share/my23cd"))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 404);
    let state: Value = client
        .get(format!("{base}/sessions/{sid}/share"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["shared"], false);

    // Revoking again is idempotent (removed:false).
    let again = client
        .delete(format!("{base}/sessions/{sid}/share"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(again["removed"], false);
}

#[tokio::test]
async fn deleting_a_shared_session_removes_its_public_link() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid = new_session(&client, &base).await;
    seed_turn(&project_dir, &sid, "hi", "hello");

    let shared: Value = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = shared["share_id"].as_str().unwrap().to_string();

    let del = client
        .delete(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);

    let page = client
        .get(format!("http://{addr}/share/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 404, "deleting the chat drops its share");
}

#[tokio::test]
async fn unknown_share_and_unknown_session_behave() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();

    // Unknown share id → HTML 404 page.
    let page = client
        .get(format!("http://{addr}/share/zzzzzz"))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 404);
    assert!(page.text().await.unwrap().contains("分享不存在"));

    // Malformed share id (forbidden characters) → 404 without touching disk.
    let bad = client
        .get(format!("http://{addr}/share/00ii11"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 404);

    // Session-scoped share routes 404 for an unknown sid.
    let base = format!("http://{addr}/api/v1");
    let resp = client
        .get(format!("{base}/sessions/s999/share"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let resp = client
        .post(format!("{base}/sessions/s999/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let resp = client
        .delete(format!("{base}/sessions/s999/share"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn shared_adopted_pi_session_upgrades_legacy_import_to_show_images() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    patele_core::create_project(
        &paths,
        &patele_core::NewProject {
            slug: "demo",
            dir: &project_dir,
            team: Some("dev"),
            owner: Some("user:web-api"),
        },
    )
    .unwrap();

    let pi_root = tmp.path().join("pi-agent");
    let bucket = pi_root
        .join("sessions")
        .join(patele_harness::execution::pi_sessions::encode_cwd(
            &project_dir.canonicalize().unwrap(),
        ));
    std::fs::create_dir_all(&bucket).unwrap();
    let pi_body = [
        serde_json::json!({"type":"session","version":3,"id":"pi-share-media","timestamp":"2026-01-01T10:00:00Z","cwd":project_dir}),
        serde_json::json!({"type":"message","id":"u1","timestamp":"2026-01-01T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"show image"},{"type":"image","data":"cG5nLWJ5dGVz","mimeType":"image/png"}]}}),
        serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"here"}]}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(
        bucket.join("2026-01-01T10-00-00_pi-share-media.jsonl"),
        pi_body,
    )
    .unwrap();

    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let mut gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let previous = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PI_CODING_AGENT_DIR", &pi_root);
    let listed = gateway.list_history_sessions("demo");
    match previous {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    assert_eq!(listed.len(), 1);
    let sid = listed[0].sid.clone();
    let first_turns =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    assert_eq!(first_turns[0].attachments.len(), 1);

    // Rewind to the previous release's text-only import (no marker) before
    // opening the public share link.
    let legacy = patele_harness::execution::turns_mirror::TurnRecord {
        turn_id: format!("{sid}-pi-import-0"),
        exec_turn_id: None,
        continues_exec_turn: None,
        ts: chrono::Utc::now(),
        vendor: "pi".into(),
        role: String::new(),
        user: "show image".into(),
        assistant: "here".into(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
    };
    let chat_dir = project_dir.join(".patele").join("chat").join(&sid);
    for marker in ["pi-import-v2", "pi-import-v3"] {
        let _ = std::fs::remove_file(chat_dir.join(marker));
    }
    std::fs::write(
        patele_harness::execution::turns_mirror::turns_jsonl_path(&project_dir, &sid),
        serde_json::to_string(&legacy).unwrap() + "\n",
    )
    .unwrap();

    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let shared: Value = client
        .post(format!("http://{addr}/api/v1/sessions/{sid}/share"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let share_id = shared["share_id"].as_str().unwrap().to_string();
    let page = client
        .get(format!("http://{addr}/share/{share_id}"))
        .send()
        .await
        .unwrap();
    let html = page.text().await.unwrap();
    assert!(html.contains("show image"), "{html}");
    let upgraded =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    assert_eq!(upgraded[0].attachments.len(), 1);
    let attachment_id = upgraded[0].attachments[0].id.clone();
    assert!(
        html.contains(&format!(
            "<img loading=\"lazy\" src=\"/share/{share_id}/media/{attachment_id}\""
        )),
        "{html}"
    );
    let media = client
        .get(format!(
            "http://{addr}/share/{share_id}/media/{attachment_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(media.status(), 200);
    assert_eq!(media.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(media.bytes().await.unwrap().as_ref(), b"png-bytes");
}

/// Settings → 分享: the centralized list endpoint returns the shares the
/// caller can see (id/sid/project/title/path/created_at) and mirrors revoke /
/// re-key; a duplicate custom id is refused with 409 + a readable error.
#[tokio::test]
async fn shares_list_endpoint_tracks_create_rekey_and_revoke() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid1 = new_session(&client, &base).await;
    let sid2 = new_session(&client, &base).await;

    let empty: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty["shares"].as_array().unwrap().len(), 0);

    let share1: Value = client
        .post(format!("{base}/sessions/{sid1}/share"))
        .json(&serde_json::json!({"share_id": "aaa233"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(share1["share_id"], "aaa233");
    let share2: Value = client
        .post(format!("{base}/sessions/{sid2}/share"))
        .json(&serde_json::json!({"share_id": "bbb255"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(share2["share_id"], "bbb255");

    let listed: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = listed["shares"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{listed}");
    let first = rows
        .iter()
        .find(|row| row["sid"] == sid1)
        .expect("share for sid1 listed");
    assert_eq!(first["id"], "aaa233");
    assert_eq!(first["project"], "demo");
    assert_eq!(first["path"], "/share/aaa233");
    assert!(first["created_at"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(first["title"].as_str().is_some());

    // Editing sid1's link to the id already used by sid2 is refused with a
    // readable 409 (the Settings panel shows this error inline).
    let clash = client
        .post(format!("{base}/sessions/{sid1}/share"))
        .json(&serde_json::json!({"share_id": "bbb255"}))
        .send()
        .await
        .unwrap();
    assert_eq!(clash.status(), 409);
    let clash_body: Value = clash.json().await.unwrap();
    assert!(
        clash_body["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("bbb255")),
        "{clash_body}"
    );

    // A unique new id re-keys the same row.
    let rekeyed: Value = client
        .post(format!("{base}/sessions/{sid1}/share"))
        .json(&serde_json::json!({"share_id": "ccc266"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rekeyed["share_id"], "ccc266");
    let listed: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = listed["shares"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "re-key replaces the id, not adds a row");
    assert!(rows.iter().any(|row| row["id"] == "ccc266"));
    assert!(!rows.iter().any(|row| row["id"] == "aaa233"));

    // Revoking removes the share from the list.
    let revoked = client
        .delete(format!("{base}/sessions/{sid2}/share"))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    let listed: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = listed["shares"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["sid"], sid1);
}

/// A registry left with two ids for one chat (older data / run-time race) is
/// collapsed to the newest single share on load, and writes keep the
/// one-share-per-chat invariant.
#[tokio::test]
async fn duplicate_share_records_for_one_chat_are_collapsed() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths.clone()).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let sid = new_session(&client, &base).await;

    let state_dir = paths.state_dir();
    std::fs::create_dir_all(&state_dir).unwrap();
    let registry = serde_json::json!({
        "shares": {
            "older2": {
                "id": "older2",
                "sid": sid,
                "project_dir": project_dir.to_string_lossy(),
                "title": "old",
                "created_at": "2026-12-19T00:00:00Z"
            },
            "newer3": {
                "id": "newer3",
                "sid": sid,
                "project_dir": project_dir.to_string_lossy(),
                "title": "new",
                "created_at": "2026-12-21T00:00:00Z"
            }
        }
    });
    std::fs::write(
        state_dir.join("shares.json"),
        serde_json::to_vec(&registry).unwrap(),
    )
    .unwrap();

    let listed: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = listed["shares"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "one share per chat survives: {listed}");
    assert_eq!(rows[0]["sid"], sid);
    assert_eq!(rows[0]["id"], "newer3", "the newest record wins");

    // The cleaned registry was persisted.
    let persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(state_dir.join("shares.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["shares"].as_object().unwrap().len(), 1);
    assert!(persisted["shares"].get("newer3").is_some());

    // Re-keying still yields exactly one share.
    let rekeyed = client
        .post(format!("{base}/sessions/{sid}/share"))
        .json(&serde_json::json!({"share_id": "aaa233"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rekeyed.status(), 200);
    let listed: Value = client
        .get(format!("{base}/shares"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["shares"].as_array().unwrap().len(), 1);
    assert_eq!(listed["shares"][0]["id"], "aaa233");
}
