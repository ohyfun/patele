//! v0.8.6 W5b ResSessions — session resource API integration tests.
//!
//! These exercise the **no-gateway** (standalone internal-web) path:
//! `AppState::new` leaves `gateway = None`, so every session endpoint must
//! return 503 (the locked W5b contract) — except the SSE endpoint, which
//! keeps the stream open and emits a one-shot `gateway_unavailable` frame
//! so a browser `EventSource` doesn't retry-loop on a 503.
//!
//! The gateway-attached happy path (create/list/turn driving a real
//! `Gateway`) needs a live daemon + harness fakes and is covered by the
//! gateway spine's own unit tests in `patele-im`; here we lock the network
//! contract + that the router builds without a route-matcher conflict
//! (`/api/v1/sessions/active` from api_v1 vs `/api/v1/sessions/{sid}` here).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, BoxStream};
use patele_core::PatelePaths;
use patele_harness::{
    AgentSpecBrief, AgentVendor, Directive, DirectiveOutcome, ExecutionMode, HarnessAdapter,
    HarnessError, SpawnCtx, ThreadEvent, ThreadHandle, ThreadStatus, TurnId, TurnInput,
};
use patele_web::{router_with_state, AppState};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::AsyncBufReadExt;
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

fn seed_role_with_model(project_dir: &std::path::Path, role: &str, model: Option<&str>) {
    let agents = project_dir.join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let model = model.map(|m| format!("model: {m}\n")).unwrap_or_default();
    std::fs::write(
        agents.join(format!("{role}.md")),
        format!("---\nname: {role}\n{model}---\n{role} body\n"),
    )
    .unwrap();
}

async fn spawn_server(state: AppState) -> SocketAddr {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost,::1");
    std::env::set_var("no_proxy", "127.0.0.1,localhost,::1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // router_with_state builds the FULL stateful_router; if the new
    // session routes conflicted with api_v1's `/api/v1/sessions/active`
    // in the matchit router, this would panic here.
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

async fn spawn_demo_gateway(
    paths: PatelePaths,
    project_dir: std::path::PathBuf,
) -> (
    SocketAddr,
    Arc<tokio::sync::Mutex<patele_im::gateway::Gateway>>,
) {
    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway = patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir);
    let principals = gateway.principals();
    let gateway = Arc::new(tokio::sync::Mutex::new(gateway));
    let addr =
        spawn_server(AppState::new(paths).with_gateway(Arc::clone(&gateway), principals)).await;
    (addr, gateway)
}

#[tokio::test]
async fn list_sessions_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let resp = reqwest::get(format!("http://{addr}/api/v1/projects/demo/sessions"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert!(body.get("error").is_some());
}

#[tokio::test]
async fn create_session_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/v1/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "reviewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}

#[tokio::test]
async fn create_session_rejects_removed_host_parameter() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/api/v1/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "host": "sat-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["error"],
        patele_im::remote_host::HOST_SPAWN_PARAM_REMOVED
    );
}

#[tokio::test]
async fn session_history_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let resp = reqwest::get(format!("http://{addr}/api/v1/sessions/s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}

#[tokio::test]
async fn session_turn_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/v1/sessions/s1/turn"))
        .json(&serde_json::json!({"text": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}

#[tokio::test]
async fn session_stop_route_is_removed() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/v1/sessions/s1/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "the stop-session endpoint is gone");
}

/// The interrupt route is wired + gated the same way: with no live gateway it
/// 503s (standalone web), proving the endpoint exists and reaches the spine's
/// `interrupt_session` path.
#[tokio::test]
async fn session_interrupt_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/v1/sessions/s1/interrupt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}

/// v0.8.22 P1 — `PATCH /sessions/{sid}` (rename) follows the same no-gateway
/// contract as every other by-sid session route.
#[tokio::test]
async fn session_patch_no_gateway_is_503() {
    let tmp = TempDir::new().unwrap();
    let addr = spawn_server(AppState::new(fake_paths(tmp.path()))).await;
    let client = reqwest::Client::new();
    let resp = client
        .patch(format!("http://{addr}/api/v1/sessions/s1"))
        .json(&serde_json::json!({"title": "new title"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}

/// The SSE endpoint must NOT 503 — it keeps the stream open and emits a
/// one-shot `gateway_unavailable` frame so a browser EventSource shows the
/// state without hammering reconnects. It is still a 200 text/event-stream.
#[tokio::test]
async fn session_events_no_gateway_streams_unavailable_notice() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(paths.progress_dir()).unwrap();
    let addr = spawn_server(AppState::new(paths)).await;

    let url = format!("http://{addr}/api/v1/sessions/s1/events");
    let resp = reqwest::get(&url).await.expect("sse get");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "text/event-stream",
    );

    let stream = resp.bytes_stream();
    use futures_util::StreamExt;
    let mapped = stream.map(|r| r.map_err(std::io::Error::other));
    let reader = tokio_util::io::StreamReader::new(mapped);
    let mut lines = tokio::io::BufReader::new(reader).lines();

    // Read until we see the `gateway_unavailable` event name (skip the
    // 15s keep-alive comment lines, which never arrive this fast anyway).
    let saw_notice = tokio::time::timeout(Duration::from_secs(5), async {
        let mut event_name: Option<String> = None;
        loop {
            let next = lines.next_line().await.ok().flatten()?;
            if let Some(rest) = next.strip_prefix("event:") {
                event_name = Some(rest.trim().to_string());
            }
            if next.is_empty() {
                if let Some(name) = event_name.take() {
                    return Some(name);
                }
            }
        }
    })
    .await
    .ok()
    .flatten();

    assert_eq!(saw_notice.as_deref(), Some("gateway_unavailable"));
}

// ── v0.8.21 history + resume + external-import (gateway-attached, real HTTP) ──

/// U4 — a session row carries `context_pct` once the session has reported its
/// context, and OMITS it before then (a fabricated `0` reads as "all the room
/// in the world", which is the opposite of the truth for a session that just
/// filled its window). Same reader the MCP roster uses, so the phone and the
/// browser can never disagree about one session.
#[tokio::test]
async fn session_rows_carry_context_pct_once_observed() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (addr, _gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let sid = client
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
        .to_string();

    let rows = |base: String, client: reqwest::Client| async move {
        client
            .get(format!("{base}/projects/demo/sessions"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };

    // Before any turn: the key is absent, never zero.
    let before = rows(base.clone(), client.clone()).await;
    assert_eq!(before.as_array().unwrap().len(), 1, "{before}");
    assert!(
        before[0].get("context_pct").is_none(),
        "unobserved context must be omitted: {before}"
    );

    // The session reports 63% of its window used.
    patele_harness::execution::turns_mirror::append_turn(
        &project_dir,
        &sid,
        &patele_harness::execution::turns_mirror::TurnRecord {
            exec_turn_id: None,
            turn_id: format!("{sid}-1"),
            ts: chrono::Utc::now(),
            vendor: "claude".into(),
            role: String::new(),
            user: String::new(),
            assistant: "ok".into(),
            usage: serde_json::Value::Null,
            status: Some(patele_harness::TurnStatus {
                model: None,
                context: Some(patele_harness::ContextUsage::known(
                    63,
                    100,
                    patele_harness::ContextSource::Reported,
                )),
                turn: 1,
                cost_usd: None,
                tokens_total: None,
            }),
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        },
    )
    .unwrap();

    let after = rows(base, client).await;
    assert_eq!(after[0]["sid"], sid.as_str());
    assert_eq!(after[0]["context_pct"], 63, "{after}");
}

/// A model switch is BOTH an in-place vendor change and a persisted pick: the
/// session must come back at the new model after a release/restart, which is
/// what makes "switch mid-conversation" a property of the SESSION rather than
/// of one process.
#[tokio::test]
async fn a_model_switch_is_applied_and_persisted() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let sid = client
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
        .to_string();

    let resp = client
        .post(format!("{base}/sessions/{sid}/model"))
        .json(&serde_json::json!({"model": "anthropic/claude-sonnet-5-5"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "anthropic/claude-sonnet-5-5");
    assert_eq!(
        body["applied"], true,
        "the resident process is switched: {body}"
    );

    // The pick survives the process: it is in meta.json, with the generation
    // pin that keeps a retired thread's `status.json` from outranking it.
    let meta = patele_harness::execution::session_meta::read_session_meta(&project_dir, &sid)
        .expect("meta.json is on disk");
    assert_eq!(meta.model.as_deref(), Some("anthropic/claude-sonnet-5-5"));
    assert_eq!(
        meta.observed_model.as_deref(),
        Some("anthropic/claude-sonnet-5-5")
    );
    assert!(
        meta.model_pinned_generation.is_some(),
        "a request-sourced model must pin its generation"
    );

    // A released session records the pick without spawning anything (internal
    // lifecycle teardown; the old user-facing stop route no longer exists).
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    let resp = client
        .post(format!("{base}/sessions/{sid}/model"))
        .json(&serde_json::json!({"model": "anthropic/claude-opus-5-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["applied"], false, "no process to switch: {body}");
    let meta = patele_harness::execution::session_meta::read_session_meta(&project_dir, &sid)
        .expect("meta.json is on disk");
    assert_eq!(meta.model.as_deref(), Some("anthropic/claude-opus-5-1"));
}

/// A thinking-level switch follows pi's own ladder and is persisted — `meta`
/// AND the `status.json` snapshot (a re-spawn prefers the observation, so
/// recording only meta would let the next resume replay the old level).
#[tokio::test]
async fn a_thinking_level_switch_is_applied_and_persisted() {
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

    let sid = client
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
        .to_string();

    // A status snapshot from an earlier turn: the switch must move its effort
    // as well, or a resume would replay the old level.
    patele_harness::execution::session_status::write_status_file(
        &project_dir,
        &sid,
        &patele_harness::ThreadStatus {
            effort: Some("low".into()),
            ..Default::default()
        },
    );

    let resp = client
        .post(format!("{base}/sessions/{sid}/effort"))
        .json(&serde_json::json!({"effort": "high"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["effort"], "high");
    assert_eq!(
        body["applied"], true,
        "the resident process is switched: {body}"
    );

    let meta = patele_harness::execution::session_meta::read_session_meta(&project_dir, &sid)
        .expect("meta.json is on disk");
    assert_eq!(meta.effort.as_deref(), Some("high"));
    let status = patele_harness::execution::session_status::read_status_file(&project_dir, &sid)
        .expect("status.json kept");
    assert_eq!(
        status.effort.as_deref(),
        Some("high"),
        "the persisted observation must carry the pick"
    );

    // An empty level has no id to send (default is a spawn-time concept).
    let resp = client
        .post(format!("{base}/sessions/{sid}/effort"))
        .json(&serde_json::json!({"effort": "  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// Deleting a chat removes the session WITH its list entry: records, vendor
/// context and the `meta.json` that every list reads. A second delete is a 404,
/// and the project's history no longer knows the sid.
#[tokio::test]
async fn deleting_a_chat_removes_its_records_and_its_list_entry() {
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

    let sid = client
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
        .to_string();

    let turns = patele_harness::execution::turns_mirror::turns_jsonl_path(&project_dir, &sid);
    let chat = patele_harness::execution::turns_mirror::chat_dir(&project_dir, &sid);
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(&turns, b"{\"turn_id\":\"t1\"}\n").unwrap();
    std::fs::write(chat.join("pi-state.json"), b"{}").unwrap();

    let resp = client
        .delete(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["deleted"], true, "{body}");

    assert!(
        !chat.exists(),
        "the whole session directory is gone (meta included), so no list can show it: {chat:?}"
    );

    // Gone from the live list AND from the stopped/history list.
    let live: Value = client
        .get(format!("{base}/projects/demo/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        live.as_array().unwrap().is_empty(),
        "no live row survives: {live}"
    );
    let history: Value = client
        .get(format!("{base}/projects/demo/sessions/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        history.as_array().unwrap().is_empty(),
        "no history row survives: {history}"
    );

    // Idempotent from the caller's point of view: the sid is simply unknown now.
    let again = client
        .delete(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 404);
}

/// End-to-end user flow over a real router + real gateway: create a session/// End-to-end user flow over a real router + real gateway: create a session
/// (meta.json lands on disk), stop it (meta.json SURVIVES the stop), the live
/// list drops it while the history list now shows it, then resume puts it back
/// into the live list (and out of history). This is the "resume any past
/// session" acceptance path exercised exactly as the SPA drives it.
#[tokio::test]
async fn history_and_resume_roundtrip_over_http() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);

    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    // 1. Create → 201 {sid:"s1"}.
    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(sid, "s1");

    // 2. meta.json was written at spawn.
    let meta_path = project_dir
        .join(".patele")
        .join("chat")
        .join(&sid)
        .join("meta.json");
    assert!(
        meta_path.exists(),
        "create must write meta.json at {meta_path:?}"
    );

    // 3. Internal stop keeps meta.json so resume can rebuild it.
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    assert!(meta_path.exists(), "stop must NOT delete meta.json");

    // 4. Live list no longer shows it.
    let live: Value = client
        .get(format!("{base}/projects/demo/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        live.as_array().unwrap().len(),
        0,
        "stopped session is not live"
    );

    // 5. History list shows exactly the one stopped session.
    let hist: Value = client
        .get(format!("{base}/projects/demo/sessions/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = hist.as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "history shows the one stopped session: {hist}"
    );
    assert_eq!(rows[0]["sid"], "s1");
    assert_eq!(rows[0]["role"], "cto");
    assert_eq!(rows[0]["origin"], "patele");

    // 6. Resume → 200 {sid:"s1"}.
    let resumed = client
        .post(format!("{base}/projects/demo/sessions/{sid}/resume"))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), 200, "resume a stopped session");
    assert_eq!(resumed.json::<Value>().await.unwrap()["sid"], "s1");

    // 7. Back in the live list…
    let live2: Value = client
        .get(format!("{base}/projects/demo/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        live2.as_array().unwrap().len(),
        1,
        "resumed session is live again"
    );
    assert_eq!(live2.as_array().unwrap()[0]["sid"], "s1");

    // 8. …and dropped from history (history excludes live sessions).
    let hist2: Value = client
        .get(format!("{base}/projects/demo/sessions/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        hist2.as_array().unwrap().len(),
        0,
        "a live session is not in history"
    );
}

// ── v0.8.22 P1 — session-title system: PATCH /api/v1/sessions/{sid} ─────────

/// Happy path + input validation for the rename route: 200 `{sid, title}`
/// with the rule-based-cleaned title persisted to meta.json (and reflected in
/// the live session list), a blank title 400s, and an unknown sid 404s.
#[tokio::test]
async fn rename_session_over_http_happy_path_and_validation() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);

    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    // Blank title → 400, meta.json untouched.
    let blank = client
        .patch(format!("{base}/sessions/{sid}"))
        .json(&serde_json::json!({"title": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(blank.status(), 400);

    // Happy path: whitespace-padded, multi-space title is rule-truncated
    // (collapsed + trimmed) server-side, never stored verbatim with padding.
    let renamed = client
        .patch(format!("{base}/sessions/{sid}"))
        .json(&serde_json::json!({"title": "  Fix   the login   bug  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 200);
    let body: Value = renamed.json().await.unwrap();
    assert_eq!(body["sid"], sid);
    assert_eq!(body["title"], "Fix the login bug");

    // meta.json on disk carries the User-sourced title.
    let meta_path = project_dir
        .join(".patele")
        .join("chat")
        .join(&sid)
        .join("meta.json");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["title"], "Fix the login bug");
    assert_eq!(meta["title_source"], "user");

    // The live session list reflects the new title too.
    let live: Value = client
        .get(format!("{base}/projects/demo/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live.as_array().unwrap()[0]["title"], "Fix the login bug");

    // Every rename reports what the VENDOR's own title surface did with it,
    // so the UI never implies a sync that didn't happen. This fake vendor has
    // no title API (like the ACP vendors) → `unsupported`.
    assert_eq!(body["vendor"], "pi");
    assert_eq!(body["vendor_sync"]["state"], "unsupported");
    assert!(body["previous"].is_null(), "first rename replaced nothing");

    // Renaming again reports what it replaced (the web toast shows it).
    let again: Value = client
        .patch(format!("{base}/sessions/{sid}"))
        .json(&serde_json::json!({"title": "Fix the logout bug"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["previous"], "Fix the login bug");
    assert_eq!(again["title"], "Fix the logout bug");

    // A non-resident session renames exactly like a live one — meta.json
    // outlives the live map, and the rail offers rename on history rows.
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    let after_stop = client
        .patch(format!("{base}/sessions/{sid}"))
        .json(&serde_json::json!({"title": "archived work"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        after_stop.status(),
        200,
        "a stopped session must still be renameable"
    );
    assert_eq!(
        after_stop.json::<Value>().await.unwrap()["title"],
        "archived work"
    );
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["title"], "archived work");
    assert_eq!(meta["title_source"], "user");

    // Unknown sid → 404.
    let unknown = client
        .patch(format!("{base}/sessions/s999"))
        .json(&serde_json::json!({"title": "whatever"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}

#[tokio::test]
async fn session_history_defaults_to_newest_100_and_pages_backwards() {
    patele_core::disable_tool_surface_bootstrap_for_tests();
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
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    for index in 0..105 {
        patele_harness::execution::turns_mirror::append_turn(
            &project_dir,
            &sid,
            &patele_harness::execution::turns_mirror::TurnRecord {
                exec_turn_id: None,
                turn_id: format!("t{index:03}"),
                ts: chrono::Utc::now(),
                vendor: "claude".into(),
                role: String::new(),
                user: format!("user {index}"),
                assistant: format!("assistant {index}"),
                usage: Value::Null,
                status: None,
                tool_calls: vec![],
                attachments: vec![],
                outcome: None,
                error_kind: None,
                error: None,
                conclusion: None,
                continues_exec_turn: None,
            },
        )
        .unwrap();
    }

    let newest: Value = client
        .get(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let events = newest["events"].as_array().unwrap();
    assert_eq!(events.len(), 100);
    assert_eq!(events.first().unwrap()["turn_id"], "t005");
    assert_eq!(events.last().unwrap()["turn_id"], "t104");
    assert_eq!(newest["has_more"], true);
    let cursor = newest["next_before"].as_str().unwrap();

    let older: Value = client
        .get(format!("{base}/sessions/{sid}?before={cursor}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let events = older["events"].as_array().unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events.first().unwrap()["turn_id"], "t000");
    assert_eq!(events.last().unwrap()["turn_id"], "t004");
    assert_eq!(older["has_more"], false);
    assert!(older["next_before"].is_null());

    let invalid = client
        .get(format!("{base}/sessions/{sid}?before=not-a-cursor"))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
}

/// ACL: a tenant may rename its OWN project's session, but a different
/// tenant (no ownership of that project) gets 404 — the same project-owned
/// gate every other `/sessions/{sid}/*` route uses (`gate_sid` →
/// `can_see_project`), proven end to end with real per-tenant tokens.
#[tokio::test]
async fn rename_session_denies_cross_tenant_project() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);

    // Two tenants; the project is owned by tenant A only.
    let mut reg = patele_core::tenants::TenantRegistry::default();
    let tenant_a = reg.add("alice");
    let tenant_b = reg.add("bob");
    reg.save(&paths.users_dir()).unwrap();
    let token_a = tenant_a.web_token.clone();
    let token_b = tenant_b.web_token.clone();

    let state_path = paths.project_state("demo");
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let mut st = patele_core::ProjectState::initial_for_team("demo".into(), "dev".into());
    st.owner = Some(format!("user:{}", tenant_a.id));
    st.save(&state_path).unwrap();
    // Tenant workspaces must live under <workspace_root>/<username>/.
    let new_project_dir = paths.workspace_root().join("alice").join("demo");
    std::fs::create_dir_all(new_project_dir.parent().unwrap()).unwrap();
    std::fs::rename(&project_dir, &new_project_dir).unwrap();
    patele_core::config::upsert_project(
        &paths.root,
        patele_core::config::ProjectEntry {
            slug: "demo".into(),
            path: new_project_dir.clone(),
            host: patele_core::LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".into(),
            installed_at: chrono::Utc::now(),
        },
    )
    .unwrap();
    let project_dir = new_project_dir;

    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    const ADMIN_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
    let state = AppState::with_auth(paths, patele_web::AuthState::enabled(ADMIN_HEX.into()))
        .with_gateway_owned(gateway);
    let addr = spawn_server(state).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}/api/v1");

    // Tenant A creates a session in its own project.
    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .header("Authorization", format!("Bearer patele:{token_a}"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "tenant A creates in its own project");
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    // Tenant B (no ownership) is denied — 404, not a leak of the sid's
    // existence.
    let denied = client
        .patch(format!("{base}/sessions/{sid}"))
        .header("Authorization", format!("Bearer patele:{token_b}"))
        .json(&serde_json::json!({"title": "hijacked"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 404, "cross-tenant rename must be denied");

    // Tenant A (the owner) can rename it.
    let ok = client
        .patch(format!("{base}/sessions/{sid}"))
        .header("Authorization", format!("Bearer patele:{token_a}"))
        .json(&serde_json::json!({"title": "my own session"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "the owning tenant can rename its session");

    // Cross-user fix (2026-07-28) — the ADMIN is gated by the same rule. `can_see_owner` keeps the
    // operator out of a tenant's PROJECT (`/projects/demo/*` 404s below), but
    // `gate_sid` used to short-circuit on `is_admin`, leaving every by-sid door
    // (read history/status/events, POST turn, rename) open on exactly the
    // resources the project door refuses. One door, one policy.
    for (method, path) in [
        ("GET", format!("{base}/sessions/{sid}")),
        ("GET", format!("{base}/sessions/{sid}/status")),
        ("GET", format!("{base}/projects/demo/sessions")),
    ] {
        let r = client
            .request(method.parse().unwrap(), &path)
            .header("Authorization", format!("Bearer patele:{ADMIN_HEX}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "admin must not reach {path}");
    }
    let admin_rename = client
        .patch(format!("{base}/sessions/{sid}"))
        .header("Authorization", format!("Bearer patele:{ADMIN_HEX}"))
        .json(&serde_json::json!({"title": "operator override"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin_rename.status(),
        404,
        "admin must not drive a tenant's session"
    );
}

// ── composer attachments (uploads + turn weaving) ──────────────────────────────

/// Seed `<project_dir>/.patele/state.json` so the uploads endpoint's
/// unknown-project gate passes (existence check only).
fn seed_project_state(project_dir: &std::path::Path, slug: &str) {
    let dir = project_dir.join(".patele");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("state.json"), format!("{{\"slug\":\"{slug}\"}}")).unwrap();
}

/// End-to-end user flow: upload a file → send a turn naming it → the turn
/// text the session receives (and the turns.jsonl user mirror shows) carries
/// the SAME `[attachment image_path="…"]` line grammar the IM path emits —
/// the vendor-generic contract every patele session is taught to `Read`.
#[tokio::test]
async fn upload_then_turn_weaves_attachment_lines_into_turn_text() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_project_state(&project_dir, "demo");

    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    // 1. Upload → 201 {path, kind:"image", name, size}; file stored under the
    //    project's patele-owned uploads dir.
    let uploaded = client
        .post(format!("{base}/projects/demo/uploads?name=shot.png"))
        .header("content-type", "image/png")
        .body(&b"png-bytes"[..])
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), 201);
    let stored: Value = uploaded.json().await.unwrap();
    assert_eq!(stored["kind"], "image");
    assert_eq!(stored["name"], "shot.png");
    assert_eq!(stored["size"], 9);
    let stored_path = stored["path"].as_str().unwrap().to_string();
    assert!(
        stored_path.contains("/.patele/uploads/"),
        "stored under the project uploads dir: {stored_path}"
    );
    assert_eq!(std::fs::read(&stored_path).unwrap(), b"png-bytes");

    // 2. Create a session, then send a turn naming the upload.
    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();
    let turned = client
        .post(format!("{base}/sessions/{sid}/turn"))
        .json(&serde_json::json!({
            "text": "look at this screenshot",
            "attachments": [{"kind": "image", "path": stored_path, "name": "shot.png"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(turned.status(), 202);

    // 3. The user mirror (what history renders + what the vendor received)
    //    carries the text plus the IM-grammar attachment line.
    let turns =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    let user_text = turns
        .iter()
        .map(|t| t.user.clone())
        .find(|u| !u.is_empty())
        .expect("user turn mirrored");
    assert!(
        user_text.contains("look at this screenshot"),
        "turn keeps the user text: {user_text}"
    );
    assert!(
        user_text.contains("[attachment image_path=\""),
        "turn gains the IM-grammar attachment line: {user_text}"
    );
}

/// The turn attachment face accepts no arbitrary paths: only files under the
/// session project's `.patele/uploads/` (stored by the upload endpoint) pass;
/// everything else is a readable 400.
#[tokio::test]
async fn turn_attachments_reject_foreign_paths_and_removed_skill_kind() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_project_state(&project_dir, "demo");
    // A real file OUTSIDE the uploads dir — must be rejected even though it exists.
    let outside = tmp.path().join("secret.txt");
    std::fs::write(&outside, "nope").unwrap();

    let factory = Arc::new(|vendor, _protocol| {
        Arc::new(FakeAdapter { vendor }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let gateway =
        patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir.clone());
    let addr = spawn_server(AppState::new(paths).with_gateway_owned(gateway)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");
    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    for (attachment, needle) in [
        (
            serde_json::json!({"kind": "file", "path": outside.to_string_lossy()}),
            "uploads dir",
        ),
        (
            serde_json::json!({"kind": "weird", "path": "/x"}),
            "unknown attachment kind",
        ),
    ] {
        let resp = client
            .post(format!("{base}/sessions/{sid}/turn"))
            .json(&serde_json::json!({"text": "hi", "attachments": [attachment]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "rejected: {attachment}");
        let body: Value = resp.json().await.unwrap();
        let err = body["error"].as_str().unwrap_or_default().to_string();
        assert!(err.contains(needle), "readable error `{err}` ~ `{needle}`");
    }

    // Bare send with NO attachments still requires text (unchanged contract).
    let resp = client
        .post(format!("{base}/sessions/{sid}/turn"))
        .json(&serde_json::json!({"text": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

/// The upload face itself: unknown project → 404; empty body → 400; a
/// hostile name is sanitized (no traversal out of the uploads dir).
#[tokio::test]
async fn upload_endpoint_guards_project_body_and_name() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_project_state(&project_dir, "demo");
    let addr = spawn_server(AppState::new(paths)).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    // Unknown project → 404 (uploads never touch disk for it).
    let resp = client
        .post(format!("{base}/projects/ghost/uploads?name=a.txt"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // Empty body → 400.
    let resp = client
        .post(format!("{base}/projects/demo/uploads?name=a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // Traversal-shaped name is sanitized to its basename — stored INSIDE the
    // uploads dir, never at the traversal target.
    let resp = client
        .post(format!(
            "{base}/projects/demo/uploads?name=..%2F..%2Fevil.sh"
        ))
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let stored: Value = resp.json().await.unwrap();
    let path = stored["path"].as_str().unwrap();
    assert!(path.contains("/.patele/uploads/"), "inside uploads: {path}");
    assert!(path.ends_with("evil.sh"), "basename kept: {path}");
    assert!(!project_dir.parent().unwrap().join("evil.sh").exists());
}

/// The step inspector's read: a recorded step comes back whole by the
/// `step_id` its activity frame carried; one not (yet) recorded is a 404.
#[tokio::test]
async fn a_recorded_step_is_served_whole_by_its_step_id() {
    patele_core::disable_tool_surface_bootstrap_for_tests();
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
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    let output = "line\n".repeat(10_000);
    patele_harness::execution::turns_mirror::append_step(
        &project_dir,
        &sid,
        patele_harness::execution::turns_mirror::StepRecord {
            step_id: "1a2b-3-sj-t1-2".into(),
            ts: chrono::Utc::now(),
            kind: "tool_call".into(),
            name: "Bash".into(),
            input: Some("{\"command\": \"seq 10000\"}".into()),
            output: Some(output.clone()),
            truncated: false,
        },
    )
    .unwrap();

    let step = client
        .get(format!("{base}/sessions/{sid}/steps/1a2b-3-sj-t1-2"))
        .send()
        .await
        .unwrap();
    assert_eq!(step.status(), 200);
    let step: Value = step.json().await.unwrap();
    assert_eq!(step["name"], "Bash");
    assert_eq!(step["output"].as_str().unwrap(), output, "served whole");
    assert_eq!(step["truncated"], false);

    let running = client
        .get(format!("{base}/sessions/{sid}/steps/1a2b-3-sj-t1-9"))
        .send()
        .await
        .unwrap();
    assert_eq!(running.status(), 404);
}

/// A turn appended to the session's Pi transcript from the CLI (`pi --resume`
/// / `pi-bolt`) is imported into the daemon mirror on the next history fetch,
/// so a web refresh shows the conversation the CLI continued.
#[tokio::test]
async fn session_history_imports_turns_appended_in_the_pi_cli() {
    use patele_harness::execution::turns_mirror::{append_turn, TurnRecord};

    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    // Create a web session, then stop it (stopped sessions are what a later
    // refresh reads from disk).
    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();

    // The web turn as patele mirrored it: a prompt row + an answer row.
    let row = |id: &str, user: &str, assistant: &str| TurnRecord {
        turn_id: id.to_string(),
        exec_turn_id: None,
        continues_exec_turn: None,
        ts: chrono::Utc::now(),
        vendor: "pi".into(),
        role: String::new(),
        user: user.to_string(),
        assistant: assistant.to_string(),
        conclusion: None,
        usage: serde_json::Value::Null,
        status: None,
        tool_calls: Vec::new(),
        attachments: Vec::new(),
        outcome: None,
        error_kind: None,
        error: None,
    };
    append_turn(&project_dir, &sid, &row("input-web-1", "from web", "")).unwrap();
    append_turn(&project_dir, &sid, &row("s1-1", "", "web answer")).unwrap();

    // The Pi transcript for the session: the web turn plus a turn the user
    // appended later from the Pi CLI.
    let transcript = project_dir.join("patele-s1.jsonl");
    let lines = [
        serde_json::json!({"type":"session","version":3,"id":"patele-s1","timestamp":"2026-01-01T00:00:00.000Z","cwd":project_dir}),
        serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"from web"}],"timestamp":1000}}),
        serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"web answer"}],"provider":"m","model":"m1","stopReason":"stop"}}),
        serde_json::json!({"type":"message","id":"u2","parentId":"a1","timestamp":"2026-01-02T00:00:00.000Z","message":{"role":"user","content":[{"type":"text","text":"from pi cli"}],"timestamp":2000}}),
        serde_json::json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-02T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"cli answer"}],"provider":"m","model":"m1","stopReason":"stop"}}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, lines + "\n").unwrap();
    let chat_dir = project_dir.join(".patele/chat").join(&sid);
    std::fs::write(
        chat_dir.join("pi-state.json"),
        serde_json::json!({"sessionId": format!("patele-{sid}"), "sessionFile": transcript})
            .to_string(),
    )
    .unwrap();

    // What the SPA does on reload: GET /api/v1/sessions/{sid}.
    let history: Value = client
        .get(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let events = history["events"].as_array().unwrap();
    let imported = events
        .iter()
        .find(|ev| ev["user"] == "from pi cli")
        .unwrap_or_else(|| panic!("CLI-appended turn must be in the web history: {history}"));
    assert_eq!(imported["assistant"], "cli answer");
    assert_eq!(events.len(), 3, "2 web rows + 1 imported turn: {history}");

    // A second refresh imports nothing twice.
    let again: Value = client
        .get(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["events"].as_array().unwrap().len(), 3);

    // The history listing reflects the imported activity (turn count + last
    // activity from the CLI turn).
    let listed: Value = client
        .get(format!("{base}/projects/demo/sessions/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row0 = listed.as_array().unwrap().first().expect("history row");
    assert_eq!(row0["sid"], sid.as_str());
    assert_eq!(row0["turn_count"], 1, "{row0}");
    let last_active = row0["last_active"].as_str().unwrap_or_default();
    assert!(
        last_active.starts_with("2026-01-02") || last_active > "2026-01-02",
        "last_active follows the imported CLI turn: {row0}"
    );
}

/// Multi-endpoint single-writer conflict over HTTP: while an external
/// `pi-bolt` CLI process holds the session transcript, driving it from the web
/// (turn / delete) answers 409 `external_session_active` and never touches the
/// files; once the CLI exits, delete removes BOTH the patele chat dir and the
/// Pi transcript file (so `pi --resume` no longer lists the deleted session).
#[tokio::test]
async fn external_pi_cli_conflict_is_409_and_delete_removes_the_pi_transcript() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();

    let transcript = project_dir.join(format!("patele-{sid}.jsonl"));
    std::fs::write(
        &transcript,
        serde_json::json!({
            "type":"session","version":3,"id":format!("patele-{sid}"),
            "timestamp":"2026-01-01T00:00:00.000Z","cwd":project_dir
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    std::fs::write(
        project_dir
            .join(".patele/chat")
            .join(&sid)
            .join("pi-state.json"),
        serde_json::json!({"sessionId": format!("patele-{sid}"), "sessionFile": transcript})
            .to_string(),
    )
    .unwrap();

    // An external pi-bolt CLI process holding `--session <transcript>`.
    let mut cli = std::process::Command::new("bash")
        .arg("-c")
        .arg("exec -a pi-bolt python3 -c 'import time; time.sleep(30)' --session \"$1\"")
        .arg("bash")
        .arg(&transcript)
        .current_dir(&project_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", cli.id())) {
            if String::from_utf8_lossy(&raw).contains("pi-bolt") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let turn = client
        .post(format!("{base}/sessions/{sid}/turn"))
        .json(&serde_json::json!({"text": "hello from web"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        turn.status(),
        409,
        "turn while an external CLI holds the session"
    );
    let body: Value = turn.json().await.unwrap();
    assert_eq!(body["error_code"], "external_session_active");
    assert!(
        body["error"].as_str().unwrap_or("").contains("pi/pi-bolt"),
        "{body}"
    );

    let delete = client
        .delete(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete.status(),
        409,
        "delete while an external CLI holds the session"
    );
    let body: Value = delete.json().await.unwrap();
    assert_eq!(body["error_code"], "external_session_active");
    assert!(transcript.is_file(), "refused delete leaves the transcript");
    assert!(
        project_dir.join(".patele/chat").join(&sid).is_dir(),
        "refused delete leaves the chat dir"
    );

    // CLI exits → delete succeeds and removes the Pi transcript too.
    let _ = cli.kill();
    let _ = cli.wait();
    let delete = client
        .delete(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 200, "delete after the CLI exits");
    assert!(!transcript.exists(), "Pi transcript removed by delete");
    assert!(!project_dir.join(".patele/chat").join(&sid).exists());

    let listed: Value = client
        .get(format!("{base}/projects/demo/sessions/history"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !listed
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sid"] == sid.as_str()),
        "deleted session must not come back: {listed}"
    );
}

/// Polling efficiency: `GET /api/v1/rail` returns every visible project's live
/// + history rows in ONE response and honors ETag/`If-None-Match` (304 with no
/// body) until something changes; `GET /api/v1/sessions/{sid}` history does
/// the same for the SessionView 5s poll.
#[tokio::test]
async fn rail_and_session_history_serve_etag_304_polls() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let state_path = paths.project_state("demo");
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    patele_core::ProjectState::initial_for_team("demo".into(), "dev".into())
        .save(&state_path)
        .unwrap();
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    // One rail request carries live + history for the visible project.
    let rail = client.get(format!("{base}/rail")).send().await.unwrap();
    assert_eq!(rail.status(), 200);
    let etag = rail
        .headers()
        .get("etag")
        .expect("rail carries an ETag")
        .to_str()
        .unwrap()
        .to_string();
    assert!(etag.starts_with('"'), "{etag}");
    let body: Value = rail.json().await.unwrap();
    assert!(
        body["projects"]["demo"]["live"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sid"] == sid.as_str()),
        "live session in rail: {body}"
    );
    assert!(body["projects"]["demo"]["history"].is_array());

    // Unchanged rail with If-None-Match → 304, empty body.
    let again = client
        .get(format!("{base}/rail"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 304);
    assert!(again.bytes().await.unwrap().is_empty());

    // Stopping the session moves it live → history: the rail changes and the
    // old ETag no longer matches.
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    let changed = client
        .get(format!("{base}/rail"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    let new_etag = changed
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(new_etag, etag);
    let body: Value = changed.json().await.unwrap();
    assert!(body["projects"]["demo"]["live"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(
        body["projects"]["demo"]["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sid"] == sid.as_str()),
        "stopped session in history: {body}"
    );

    // Session history ETag: full body first, then 304 on If-None-Match.
    let first = client
        .get(format!("{base}/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let hist_etag = first
        .headers()
        .get("etag")
        .expect("history carries an ETag")
        .to_str()
        .unwrap()
        .to_string();
    let replay = client
        .get(format!("{base}/sessions/{sid}"))
        .header("if-none-match", &hist_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), 304);
    assert!(replay.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn session_vendor_endpoint_switches_live_and_records_stopped_sessions() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    // Unknown backend → 400.
    let bad = client
        .post(format!("{base}/sessions/{sid}/vendor"))
        .json(&serde_json::json!({"vendor": "claude"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    // Live session switches immediately (respawned on the new backend).
    let switched = client
        .post(format!("{base}/sessions/{sid}/vendor"))
        .json(&serde_json::json!({"vendor": "pi-bolt"}))
        .send()
        .await
        .unwrap();
    assert_eq!(switched.status(), 200);
    let body: Value = switched.json().await.unwrap();
    assert_eq!(body["vendor"], "pi-bolt");
    assert_eq!(body["applied"], true);
    let live: Value = client
        .get(format!("{base}/projects/demo/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live.as_array().unwrap()[0]["vendor"], "pi-bolt");

    // Stopped session records the choice for its next resume.
    gateway
        .lock()
        .await
        .stop_session_detached(&sid)
        .await
        .unwrap();
    let stopped = client
        .post(format!("{base}/sessions/{sid}/vendor"))
        .json(&serde_json::json!({"vendor": "pi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), 200);
    let body: Value = stopped.json().await.unwrap();
    assert_eq!(body["vendor"], "pi");
    assert_eq!(body["applied"], false);
    let meta_path = project_dir
        .join(".patele")
        .join("chat")
        .join(&sid)
        .join("meta.json");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["vendor"], "pi");
}

#[tokio::test]
async fn scheduled_message_can_be_edited_while_pending() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    let item: Value = client
        .post(format!("{base}/sessions/{sid}/scheduled"))
        .json(&serde_json::json!({"text": "first draft", "when": "+30m"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = item["id"].as_str().unwrap().to_string();

    // Edit text only: the fire time stays untouched (not rounded/rewritten).
    let edited: Value = client
        .patch(format!("{base}/sessions/{sid}/scheduled/{id}"))
        .json(&serde_json::json!({"text": "second draft"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited["id"], id);
    assert_eq!(edited["text"], "second draft");
    assert_eq!(edited["send_at"], item["send_at"]);

    // Edit the time too (daemon-local `YYYY-MM-DD HH:MM` parser).
    let future = (chrono::Local::now() + chrono::Duration::minutes(45))
        .format("%Y-%m-%d %H:%M")
        .to_string();
    let edited: Value = client
        .patch(format!("{base}/sessions/{sid}/scheduled/{id}"))
        .json(&serde_json::json!({"text": "final", "when": future}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited["text"], "final");
    assert_ne!(edited["send_at"], item["send_at"]);

    // Invalid edits are rejected with a JSON error.
    let blank = client
        .patch(format!("{base}/sessions/{sid}/scheduled/{id}"))
        .json(&serde_json::json!({"text": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(blank.status(), 400);
    let past = client
        .patch(format!("{base}/sessions/{sid}/scheduled/{id}"))
        .json(&serde_json::json!({"when": "+0m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(past.status(), 400);
    let unknown = client
        .patch(format!("{base}/sessions/{sid}/scheduled/d999"))
        .json(&serde_json::json!({"text": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);

    // The list reflects the edit; the queue is still one pending row.
    let list: Value = client
        .get(format!("{base}/sessions/{sid}/scheduled"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["text"], "final");

    // The gateway itself owns the failed-row rejection (409) — covered by the
    // `scheduled_edit_updates_pending_text_and_time_only` unit test.
    let _ = gateway;
}

#[tokio::test]
async fn cron_task_endpoints_and_preview_work() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/sessions"))
        .json(&serde_json::json!({"role": "cto", "vendor": "pi"}))
        .send()
        .await
        .unwrap();
    let sid = created.json::<Value>().await.unwrap()["sid"]
        .as_str()
        .unwrap()
        .to_string();

    // Preview validates standard 5-field cron and returns the next runs.
    let preview: Value = client
        .post(format!("{base}/cron/preview"))
        .json(&serde_json::json!({"cron": "*/15 * * * *"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview["valid"], true);
    assert_eq!(preview["next"].as_array().unwrap().len(), 3);
    assert!(preview["timezone"].as_str().is_some());
    let bad = client
        .post(format!("{base}/cron/preview"))
        .json(&serde_json::json!({"cron": "99 * * * *"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    // Create a cron task on the session.
    let task: Value = client
        .post(format!("{base}/sessions/{sid}/cron-tasks"))
        .json(&serde_json::json!({"text": "check the build", "cron": "0 9 * * 1-5"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = task["id"].as_str().unwrap().to_string();
    assert_eq!(task["text"], "check the build");
    assert_eq!(task["cron"], "0 9 * * 1-5");
    assert_eq!(task["enabled"], true);
    assert!(task["next_run_at"].as_str().is_some());

    // Invalid cron on create → 400.
    let bad_create = client
        .post(format!("{base}/sessions/{sid}/cron-tasks"))
        .json(&serde_json::json!({"text": "x", "cron": "not cron"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_create.status(), 400);

    // List returns the task.
    let list: Value = client
        .get(format!("{base}/sessions/{sid}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id);

    // The rail carries the cron-marked session ids (sidebar clock icon) and
    // the future-task session ids (sidebar badge count).
    let rail: Value = client
        .get(format!("{base}/rail"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        rail["cron_sids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == &sid),
        "rail cron_sids must include the session with a cron task: {rail}"
    );
    assert!(
        rail["scheduled_sids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == &sid),
        "rail scheduled_sids counts sessions with future tasks: {rail}"
    );

    // Global history endpoint lists the task across projects.
    let all: Value = client
        .get(format!("{base}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tasks = all["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{all}");
    assert_eq!(tasks[0]["id"], id);
    assert_eq!(tasks[0]["project"], "demo");

    // Disable, edit text/cron, then delete.
    let patched: Value = client
        .patch(format!("{base}/sessions/{sid}/cron-tasks/{id}"))
        .json(&serde_json::json!({"enabled": false, "text": "updated", "cron": "0 9 * * *"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["enabled"], false);
    assert_eq!(patched["text"], "updated");
    assert_eq!(patched["cron"], "0 9 * * *");

    let deleted = client
        .delete(format!("{base}/sessions/{sid}/cron-tasks/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let list: Value = client
        .get(format!("{base}/sessions/{sid}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.as_array().unwrap().is_empty());
    let rail: Value = client
        .get(format!("{base}/rail"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !rail["cron_sids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == &sid),
        "deleted cron task clears the rail mark: {rail}"
    );
    assert!(
        !rail["scheduled_sids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == &sid),
        "deleted cron task clears the future count: {rail}"
    );
    let all: Value = client
        .get(format!("{base}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(all["tasks"].as_array().unwrap().is_empty());
    let _ = gateway;
}

#[tokio::test]
async fn deferred_project_cron_task_does_not_create_session_until_due() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    seed_role_with_model(&project_dir, "cto", None);
    let (addr, gateway) = spawn_demo_gateway(paths, project_dir.clone()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/api/v1");

    let created = client
        .post(format!("{base}/projects/demo/cron-tasks"))
        .json(&serde_json::json!({
            "text": "morning summary",
            "cron": "30 9 * * *",
            "vendor": "pi",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let task: Value = created.json().await.unwrap();
    let id = task["id"].as_str().unwrap().to_string();
    assert_eq!(task["sid"], "");
    assert_eq!(task["deferred"], true);
    assert_eq!(task["project"], "demo");

    // No empty session was created before the first fire.
    assert!(gateway.lock().await.session_views().is_empty());
    assert_eq!(
        patele_im::cron::read_pending_cron(&project_dir)
            .unwrap()
            .len(),
        1
    );

    let all: Value = client
        .get(format!("{base}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tasks = all["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], id);
    assert_eq!(tasks[0]["project"], "demo");
    assert_eq!(tasks[0]["deferred"], true);

    let rail: Value = client
        .get(format!("{base}/rail"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(rail["cron_sids"].as_array().unwrap().is_empty());
    assert!(
        rail["scheduled_sids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == &format!("deferred:demo:{id}")),
        "deferred tasks count as future scheduled sessions: {rail}"
    );

    // Deferred tasks are edited/deleted through the project-scoped routes.
    let patched: Value = client
        .patch(format!("{base}/projects/demo/cron-tasks/{id}"))
        .json(&serde_json::json!({"text": "edited summary", "cron": "45 9 * * *"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched["text"], "edited summary");
    assert_eq!(patched["cron"], "45 9 * * *");
    assert_eq!(patched["deferred"], true);

    let deleted = client
        .delete(format!("{base}/projects/demo/cron-tasks/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    assert!(gateway.lock().await.session_views().is_empty());
    assert!(patele_im::cron::read_pending_cron(&project_dir)
        .unwrap()
        .is_empty());
    let all: Value = client
        .get(format!("{base}/cron-tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(all["tasks"].as_array().unwrap().is_empty());
    let rail: Value = client
        .get(format!("{base}/rail"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(rail["scheduled_sids"].as_array().unwrap().is_empty());
}
