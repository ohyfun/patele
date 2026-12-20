//! v0.9.0 W1 (F1/G4) — `POST /mcp` with a session bearer
//! `patele-sid:<sid>:<secret>`: the four-field caller identity is injected so
//! the Ambient principal gate authenticates the live session and derives the
//! project slug SERVER-side. Proves session_* over HTTP works (pre-fix it
//! failed closed with "no project scope"), plus the auth-negative cases.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};

use futures::stream::{self, BoxStream};
use patele_core::PatelePaths;
use patele_harness::{
    AgentSpecBrief, AgentVendor, Directive, DirectiveOutcome, ExecutionMode, HarnessAdapter,
    HarnessError, SpawnCtx, ThreadEvent, ThreadHandle, ThreadStatus, TurnId, TurnInput,
};
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
        projects_root: root.join("projects"),
    }
}

/// A fake harness that records each spawned session's per-session secret, so a
/// test can construct a real `patele-sid:<sid>:<secret>` bearer.
#[derive(Clone)]
struct SecretRecordingAdapter {
    vendor: AgentVendor,
    secrets: Arc<StdMutex<HashMap<String, String>>>,
    /// Stands in for a vendor that uses its principal DURING the spawn
    /// (OpenCode's `session/new`, Pi's bridge `session_start`): filled by the
    /// test once the gateway exists, read inside `start_thread`.
    principals: Arc<StdMutex<Option<Arc<patele_im::principals::SessionPrincipals>>>>,
    /// What that mid-spawn verification returned.
    verified_during_spawn: Arc<StdMutex<Option<bool>>>,
}

#[async_trait::async_trait]
impl HarnessAdapter for SecretRecordingAdapter {
    fn name(&self) -> &'static str {
        "mcp-bearer-test"
    }
    fn vendor(&self) -> AgentVendor {
        self.vendor
    }
    async fn start_thread(
        &self,
        _spec: &AgentSpecBrief,
        ctx: &SpawnCtx,
    ) -> Result<ThreadHandle, HarnessError> {
        self.secrets
            .lock()
            .unwrap()
            .insert(ctx.sid.clone(), ctx.secret.clone());
        // The vendor's tool-face handshake, at the only moment that matters.
        let registry = self.principals.lock().unwrap().clone();
        if let Some(registry) = registry {
            let ok = registry.verify(&ctx.sid, &ctx.secret).is_some();
            *self.verified_during_spawn.lock().unwrap() = Some(ok);
        }
        Ok(ThreadHandle {
            vendor: self.vendor,
            mode: ExecutionMode::Chat,
            identity: format!("{}-{}", ctx.slug, ctx.sid),
            started_at: chrono::Utc::now(),
            raw_extras: Value::Null,
        })
    }
    async fn submit_turn(
        &self,
        _h: &ThreadHandle,
        _input: TurnInput,
    ) -> Result<TurnId, HarnessError> {
        Ok(TurnId::new("turn-mcp-bearer"))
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
            reason: "mcp-bearer-test".into(),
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

async fn post_mcp(addr: SocketAddr, bearer: &str, body: Value) -> reqwest::Response {
    client()
        .post(format!("http://{addr}/mcp"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {bearer}"))
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// Build a gateway with one live session and return (AppState, sid, secret).
/// `auth` sets the web gate: `AuthState::enabled(...)` reproduces the
/// production non-loopback bind (the configuration where `/mcp` behind
/// `auth_layer` used to 401 session bearers).
async fn state_with_one_session(paths: PatelePaths, auth: AuthState) -> (AppState, String, String) {
    let (app, sid, secrets) = state_with_one_session_and_secrets(paths, auth).await;
    let secret = secrets
        .lock()
        .unwrap()
        .get(&sid)
        .cloned()
        .expect("adapter recorded the session secret");
    (app, sid, secret)
}

async fn state_with_one_session_and_secrets(
    paths: PatelePaths,
    auth: AuthState,
) -> (AppState, String, Arc<StdMutex<HashMap<String, String>>>) {
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let secrets: Arc<StdMutex<HashMap<String, String>>> = Arc::new(StdMutex::new(HashMap::new()));
    let secrets_f = Arc::clone(&secrets);
    let principals_cell: Arc<StdMutex<Option<Arc<patele_im::principals::SessionPrincipals>>>> =
        Arc::new(StdMutex::new(None));
    let verified: Arc<StdMutex<Option<bool>>> = Arc::new(StdMutex::new(None));
    let (principals_f, verified_f) = (Arc::clone(&principals_cell), Arc::clone(&verified));
    let factory = Arc::new(move |vendor, _protocol| {
        Arc::new(SecretRecordingAdapter {
            vendor,
            secrets: Arc::clone(&secrets_f),
            principals: Arc::clone(&principals_f),
            verified_during_spawn: Arc::clone(&verified_f),
        }) as Arc<dyn HarnessAdapter + Send + Sync>
    });
    let mut gateway = patele_im::gateway::Gateway::new_with_factory(factory, "demo", project_dir);
    *principals_cell.lock().unwrap() = Some(gateway.principals());
    let sid = gateway
        .create_session_api(
            "demo".into(),
            "reviewer".into(),
            AgentVendor::Pi,
            patele_harness::PermissionMode::Skip,
        )
        .await
        .unwrap()
        .sid;
    assert_eq!(
        secrets.lock().unwrap().get(&sid).map(String::len),
        Some(32),
        "the minted secret is 128-bit hex"
    );
    // THE regression this registry exists for: OpenCode dials `/mcp` inside
    // `session/new` and Pi's bridge blocks `session_start` on `initialize` +
    // `tools/list`. When the principal was only registered at apply, that
    // handshake 401'd and OpenCode burned a 30s startup timeout on every
    // managed spawn.
    assert_eq!(
        *verified.lock().unwrap(),
        Some(true),
        "the session principal must verify WHILE the vendor is spawning"
    );
    let app = AppState::with_auth(paths, auth).with_gateway_owned(gateway);
    (app, sid, secrets)
}

/// A vendor uses its principal DURING spawn — OpenCode dials `/mcp` inside
/// `session/new`, Pi's bridge blocks `session_start` on `initialize` +
/// `tools/list`. Before the principal registry, that authenticated against a
/// session that was not in the live map yet, so it 401'd and OpenCode burned
/// its 30s MCP startup timeout on EVERY managed spawn.
///
/// A reserved principal must therefore be able to DISCOVER its tool face — and
/// nothing more, because the session it belongs to does not exist yet.
#[tokio::test]
async fn a_spawning_principal_can_list_its_tools_but_not_call_them() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, _sid, _secret) = state_with_one_session(paths, AuthState::disabled()).await;
    // A sid that is mid-spawn: reserved, never applied.
    let principals = app
        .session_principals
        .as_ref()
        .expect("the registry travels with the gateway")
        .clone();
    principals.reserve(
        "s99",
        "spawning-secret",
        patele_im::principals::PrincipalFacts::new("demo", "reviewer", 0),
    );
    let addr = spawn_server(app).await;
    let bearer = "patele-sid:s99:spawning-secret".to_string();

    // Discovery: what the vendor's handshake actually needs.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(resp.status(), 200, "a spawning session must not be 401'd");
    let body: Value = resp.json().await.unwrap();
    let tools = body["result"]["tools"]
        .as_array()
        .expect("tools/list answers a spawning principal");
    assert!(!tools.is_empty(), "the tool face must be discoverable");

    // …and it is the face the spawn ASKED for, not the full one. The child's
    // MCP client fetches this list exactly once, during startup, so a face
    // resolved later is a face it never sees (measured 2026-08-31: a
    // `tools:"none"` child was served six tools here and went on to call one).
    principals.reserve(
        "s98",
        "muted-secret",
        patele_im::principals::PrincipalFacts {
            tool_face: Some("none".into()),
            parent_sid: Some("s1".into()),
            ..patele_im::principals::PrincipalFacts::new("demo", "", 1)
        },
    );
    let resp = post_mcp(
        addr,
        "patele-sid:s98:muted-secret",
        json!({"jsonrpc":"2.0","id":9,"method":"tools/list","params":{}}),
    )
    .await;
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["tools"].as_array().map(Vec::len),
        Some(0),
        "a mid-spawn child hired with no tools must list none: {body}"
    );

    // Authority: withheld until the session is real.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    let body: Value = resp.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("still starting"),
        "a session that does not exist yet must not be able to act: {body}"
    );

    // …and a wrong secret is still just 401, spawning or not.
    let resp = post_mcp(
        addr,
        "patele-sid:s99:wrong",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(resp.status(), 401);
}

/// The full sid-bearer round-trip: agent_read + agent (with the slug
/// derived server-side) both succeed under `patele-sid:<sid>:<secret>`.
#[tokio::test]
async fn session_bearer_round_trip_list_and_spawn() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");

    // agent_read authenticates by principal and reaches the live gateway.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "list: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"sessions\""), "got: {text}");

    // agent with NO caller-supplied project — the slug is derived
    // server-side from the caller's session (demo). Roleless keeps it simple.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
               "params":{"name":"agent","arguments":{"vendor":"pi","task":"hello"}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "spawn: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let spawned: Value = serde_json::from_str(text).unwrap();
    assert!(spawned["sid"].is_string(), "spawn: {text}");
    assert!(
        spawned["sid"].as_str().is_some_and(|s| s != sid),
        "spawn must mint a NEW sid, got: {text}"
    );
    // v0.9.2 — an Ambient spawn carries the delegation-parent edge: the
    // server-verified caller sid, depth = parent + 1, and the caller label.
}

/// The per-caller face reaches the wire: a session bearer's `initialize` is
/// answered with instructions that NAME the caller. Without the transport
/// injecting the caller identity on non-`tools/call` methods, the daemon can
/// only serve the anonymous full face, and a leaf pays an orchestrator's bill.
#[tokio::test]
async fn initialize_under_a_session_bearer_states_the_caller_identity() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");

    // No `params` at all — the shape a minimal client actually sends.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let instructions = body["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains(&format!(
            "You are {sid} in project demo. Completion notifications from your hires arrive here."
        )),
        "identity + delivery fact missing: {instructions}"
    );
    assert!(
        instructions.contains("Read those files before answering"),
        "the attachment policy is unconditional: {instructions}"
    );
}

/// THE v0.9.2 regression: with the web gate ENABLED (production default — the
/// daemon binds non-loopback), a session bearer must still reach `/mcp`.
/// Pre-fix, `/mcp` sat behind `auth_layer`, which only understands
/// `patele:<hex>` and 401'd `patele-sid:...` before the handler ran — managed
/// sessions lost their Ambient identity, their calls fell back to
/// admin-authenticated servers, and every A2A spawn came out rootless
/// (`parent_sid: null`). Also pins that the fallback it fell back TO is gone:
/// the live web token — the one this very `AuthState` accepts for `/api/v1/**` —
/// is refused here, so there is no longer a tier a lost identity can land on.
#[tokio::test]
async fn auth_enabled_session_bearer_reaches_mcp_and_spawn_links_parent() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) =
        state_with_one_session(paths, AuthState::enabled(TOKEN_HEX.into())).await;
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");

    // The exact call that used to die at the outer layer with a plain-text 401
    // before require_mcp_auth could accept the session bearer.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "session bearer must pass /mcp with the web gate enabled"
    );

    // Ambient spawn → the delegation-parent edge is the caller's sid.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
               "params":{"name":"agent","arguments":{"vendor":"pi","task":"hello"}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "ambient spawn: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let spawned: Value = serde_json::from_str(text).unwrap();
    assert!(spawned["sid"].is_string(), "ambient spawn: {text}");

    // The VALID web token — the same one `AuthState::enabled` accepts on every
    // `/api/v1` route — buys nothing here. It used to be an owner front door that
    // spawned rootlessly into any project it named; that tier is deleted, because
    // a credential shared by every process of a vendor cannot say who is calling.
    let resp = post_mcp(
        addr,
        &format!("patele:{TOKEN_HEX}"),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
               "params":{"name":"agent","arguments":{"vendor":"pi","task":"hello","project":"demo"}}}),
    )
    .await;
    assert_eq!(
        resp.status(),
        401,
        "the web-token family is not an MCP credential"
    );

    // Garbage bearers of BOTH families are still rejected.
    let resp = post_mcp(
        addr,
        "patele:deadbeef",
        json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(resp.status(), 401, "bad admin bearer → 401");
    let resp = post_mcp(
        addr,
        &format!("patele-sid:{sid}:ffffffffffffffffffffffffffffffff"),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(resp.status(), 401, "bad session bearer → 401");
}

/// A verified session principal may REFINE its edge with `parent_sid`, but
/// only onto a live session in its own project — and a miss is loud.
///
/// The declaration is not a second identity source: it never lets a caller
/// mount children in somebody else's tree. What it does buy is the flow
/// runner, which connects as an enrolled client acting FOR the managed session
/// that launched it; without a refinement its hires would mount as roots and
/// the topology would lose an edge that really exists. So the daemon validates
/// the name against the live set SCOPED TO THE CALLER'S PROJECT — same project
/// is same owner, so the caller stamps no authority it does not already hold —
/// and refuses an unknown sid rather than silently rooting the spawn. The
/// refusal is deliberately worded identically for "no such sid" and "someone
/// else's sid": sids are monotonic, so a distinguishing error would be an
/// enumeration oracle.
#[tokio::test]
async fn a_verified_principal_refines_its_edge_only_onto_a_live_session_it_can_see() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");

    // Declaring your OWN sid is inert — the principal already answers it.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":"agent",
                         "arguments":{"vendor":"pi","task":"hello","parent_sid":sid}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "self-declaration: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let spawned: Value = serde_json::from_str(text).unwrap();
    let child = spawned["sid"]
        .as_str()
        .expect("spawn returns a sid")
        .to_string();

    // A sid nobody can see is refused, not silently ignored: a runner that
    // names the wrong parent must hear about it, not quietly become a root.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
               "params":{"name":"agent",
                         "arguments":{"vendor":"pi","task":"hello","parent_sid":"s404"}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["isError"], true,
        "unknown parent_sid: {body}"
    );
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("is not a live session in your project"),
        "unknown parent_sid must say so: {text}"
    );

    // A live session in the caller's OWN project is a legitimate refinement.
    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
               "params":{"name":"agent",
                         "arguments":{"vendor":"pi","task":"hello","parent_sid":child}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["isError"], false,
        "sibling refinement: {body}"
    );
}

/// Deterministic fake-Codex acceptance: build the exact
/// `thread/start.config.mcp_servers.patele` HTTP entry, then use its URL and
/// Authorization header against the real `/mcp` route. This composes the
/// harness-side config builder with the daemon principal gate; a field-name,
/// bearer, or auth-prefix drift fails here instead of only in a live CLI.
/// The credential a managed session is actually handed — the bearer baked into
/// its bridge child env — must pass the `/mcp` session-principal gate and be
/// served as THAT session's identity, with no stdio child anywhere in it.
#[tokio::test]
async fn the_bridge_child_env_credential_passes_the_session_principal_gate() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let addr = spawn_server(app).await;
    let url = format!("http://{addr}/mcp");

    let ep = patele_harness::execution::mcp_config::SessionMcpEndpoint::at(&url, &sid, &secret)
        .expect("live session principal produces a bridge endpoint");
    let env = patele_harness::execution::mcp_config::project_bridge_child_env(&ep);
    let get = |key: &str| {
        env.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        get(patele_harness::execution::mcp_config::BRIDGE_MCP_URL_ENV),
        url
    );
    let bearer = get(patele_harness::execution::mcp_config::BRIDGE_MCP_BEARER_ENV);
    assert_eq!(
        bearer,
        format!("patele-sid:{sid}:{secret}"),
        "the bridge env must carry this session's own principal"
    );
    // One wire form: HTTP against the daemon. A spawn-capable key would
    // re-open the self-referential init path the HTTP move closed.
    assert_eq!(env.len(), 2, "only the url + bearer keys arrive: {env:?}");

    let resp = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":41,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["isError"], false, "bridge endpoint: {body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&sid),
        "authenticated caller session missing: {text}"
    );
}

/// A wrong secret or an unknown sid → 401 (the session bearer fails to resolve
/// a principal, so the handler rejects before dispatch).
#[tokio::test]
async fn session_bearer_wrong_secret_or_unknown_sid_is_401() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, _secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let addr = spawn_server(app).await;

    let wrong = post_mcp(
        addr,
        &format!("patele-sid:{sid}:ffffffffffffffffffffffffffffffff"),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(wrong.status(), 401, "wrong secret → 401");

    let unknown = post_mcp(
        addr,
        "patele-sid:s999:deadbeefdeadbeefdeadbeefdeadbeef",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(unknown.status(), 401, "unknown sid → 401");
}

/// After the session is stopped, its bearer goes stale: the principal no longer
/// resolves, so a subsequent call is denied (401).
#[tokio::test]
async fn session_bearer_denied_after_stop() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let gw = app.gateway.clone().expect("gateway attached");
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");

    // Works before stop.
    let ok = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(ok.status(), 200);

    // Stop the session → the principal no longer resolves.
    gw.lock().await.stop_session_detached(&sid).await.unwrap();

    let denied = post_mcp(
        addr,
        &bearer,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
               "params":{"name":"agent_read","arguments":{}}}),
    )
    .await;
    assert_eq!(denied.status(), 401, "stale bearer after stop → 401");
}

#[tokio::test]
async fn session_bearer_chat_send_file_delivers_to_web_session() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let source = project_dir.join("art").join("snow_dog_walk.png");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"png-bytes").unwrap();

    let (app, sid, secret) = state_with_one_session(paths, AuthState::disabled()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = app.with_mcp(Some(tx), None);
    let addr = spawn_server(app).await;
    let bearer = format!("patele-sid:{sid}:{secret}");
    let resp = post_mcp(
        addr,
        &bearer,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "chat_send_file",
                "arguments": {
                    "path": source.to_string_lossy(),
                    "caption": "the snow dog"
                }
            }
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["isError"], false,
        "chat_send_file failed: {body}"
    );
    let turned =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    assert_eq!(turned.len(), 1, "{turned:?}");
    assert_eq!(turned[0].attachments.len(), 1);
    assert_eq!(
        turned[0].attachments[0].kind,
        patele_harness::execution::turns_mirror::AttachmentRefKind::Image
    );
    let event = rx.try_recv().expect("web delivery event");
    assert_eq!(event.channel, "web");
    assert_eq!(event.sid.as_deref(), Some(sid.as_str()));
    assert_eq!(event.attachments.len(), 1);
}

#[tokio::test]
async fn web_auto_resume_routes_chat_send_file_to_web_uploads() {
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    let project_dir = paths.projects_root.join("demo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let source = project_dir.join("art").join("snow_dog_walk.png");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"png-bytes").unwrap();

    let (app, sid, secrets) =
        state_with_one_session_and_secrets(paths, AuthState::disabled()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = app.with_mcp(Some(tx), None);
    let gateway = app.gateway.clone().expect("gateway");
    let addr = spawn_server(app).await;
    let c = client();

    let stopped = c
        .post(format!("http://{addr}/api/v1/sessions/{sid}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        stopped.status(),
        200,
        "stop: {}",
        stopped.text().await.unwrap()
    );

    let turn = c
        .post(format!("http://{addr}/api/v1/sessions/{sid}/turn"))
        .json(&json!({"text": "generate an image"}))
        .send()
        .await
        .unwrap();
    assert!(
        turn.status().is_success(),
        "auto-resume turn failed: {}",
        turn.status()
    );

    let target = gateway
        .lock()
        .await
        .reply_target_for(&sid)
        .expect("live target");
    assert_eq!(
        target.channel, "web",
        "auto-resume must bind the web channel"
    );
    assert_eq!(target.chat_id, "web-api");

    let secret = secrets
        .lock()
        .unwrap()
        .get(&sid)
        .cloned()
        .expect("resumed session secret");
    let bearer = format!("patele-sid:{sid}:{secret}");
    let resp = post_mcp(
        addr,
        &bearer,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "chat_send_file",
                "arguments": {
                    "path": source.to_string_lossy(),
                    "caption": "the snow dog"
                }
            }
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["result"]["isError"], false,
        "chat_send_file failed: {body}"
    );
    let turns =
        patele_harness::execution::turns_mirror::read_all_turns(&project_dir, &sid).unwrap();
    assert!(
        turns.iter().any(|turn| turn
            .attachments
            .iter()
            .any(|a| a.name == "snow_dog_walk.png")),
        "image attachment must be persisted for history/share: {turns:?}"
    );
    let event = rx.try_recv().expect("web delivery event");
    assert_eq!(event.channel, "web");
    assert_eq!(event.sid.as_deref(), Some(sid.as_str()));
    assert_eq!(event.attachments.len(), 1);
}
