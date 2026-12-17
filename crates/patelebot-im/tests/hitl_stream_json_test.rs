//! End-to-end proof that `run_daemon_with_shutdown` wires the production
//! HITL resolver onto the Pi RPC adapter singleton — the pi-only fork's
//! counterpart of the original v0.8.22 P0-2 stream-json test.
//!
//! Before that fix, the adapter factory built the stream-json adapter with
//! NO `CanUseToolResolver`, so a `hitl` session's tool-approval
//! reverse-RPCs silently denied with **no IM/web prompt ever rendered** —
//! the `/new … hitl` receipt promised "non-allowlist tools need IM approval"
//! but nobody was ever asked. The daemon now wires the SAME
//! [`patelebot_im::hitl::GatewayCanUseToolResolver`] onto BOTH adapter
//! singletons (`set_resolver` for stream-json, `set_interaction_resolver`
//! for pi), and this file pins the pi side of that wiring.
//!
//! This drives the REAL `PiRpcAdapter` (via `PATELEBOT_PI_BIN` pointing at
//! the deterministic fake pi — the same fixture
//! `patelebot-harness/tests/pi_bridge_test.rs` uses) through the actual
//! composition-root wiring path (`DaemonArgs::gateway` +
//! `DaemonArgs::pi_rpc_adapter`, exactly what `patelebot start` builds via
//! `build_gateway_for_daemon`): `/new pi helper hitl` spawns a real hitl
//! session, a turn triggers a permission reverse-RPC for a non-allowlist
//! tool, and the test asserts the resulting approval prompt actually reaches
//! the gateway's pending-approval registry (observable via the rendered
//! Approve/Deny buttons in the MockChannel outbox) — then resolves it
//! through [`patelebot_im::gateway::Gateway::resolve_web_selection`], the
//! SAME machinery an IM inline-button click or a web `POST …/resolve` use,
//! and asserts allow → tool runs / deny → tool blocked but the TURN STILL
//! COMPLETES (never killed).

#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use patelebot_im::daemon::{
    default_adapter_factory_with_pi_handle, run_daemon_with_shutdown, DaemonArgs,
};
use patelebot_im::gateway::Gateway;
use patelebot_im::transport::providers::mock::MockChannel;
use patelebot_im::transport::{Channel, SendMessage};
use tempfile::TempDir;
use tokio::sync::Mutex;

/// Serialize this file's env-mutating tests (mirrors every other
/// `patelebot-im` integration test file — `HOME` / `PATELEBOT_PI_BIN` /
/// `PATELEBOT_PI_FAKE_*` are process-global).
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex as StdMutex, OnceLock};
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn isolate_home() -> TempDir {
    let tmp = TempDir::new().unwrap();
    std::env::set_var("HOME", tmp.path());
    // PATELEBOT_HOME wins over HOME in the root resolvers; a shell that
    // exports it would redirect every "isolated" write back into the
    // REAL ~/.patelebot. Pin both.
    std::env::set_var("PATELEBOT_HOME", tmp.path().join(".patelebot"));
    tmp
}

/// The harness fixture every pi test in this workspace shares: a
/// deterministic fake `pi` that speaks the RPC protocol, emulates the
/// patelebot bridge (it dials the session MCP endpoint itself), and turns a
/// `hitl:<tool>:<anything>` user message into a permission reverse-RPC whose
/// verdict follows the resolver's answer — allow → `approved:<tool>`,
/// deny → `continued-after-deny:<tool>`; the turn ALWAYS completes.
fn fake_pi() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../patelebot-harness/tests/fixtures/pi_rpc/fake_pi.py")
        .canonicalize()
        .unwrap()
}

/// A managed Pi session's tool surface IS the patelebot bridge, and the
/// fake's startup handshake dials `initialize` + `tools/list` against the
/// session MCP endpoint — so every spawn here needs a stub to dial. The
/// adapter refuses a partial tool set, so serve exactly the eight the bridge
/// contract requires. (Same dependency-free stub as
/// `tests/pi_reachability_test.rs`: JSON-RPC over `Connection: close`.)
async fn start_stub_mcp() -> (tokio::task::JoinHandle<()>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let Ok(read) = socket.read(&mut buf).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..read]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..at]).to_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if raw.len() >= at + 4 + len {
                            break raw[at + 4..at + 4 + len].to_vec();
                        }
                    }
                };
                let request: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let result = match request["method"].as_str().unwrap_or_default() {
                    "tools/list" => serde_json::json!({
                        "tools": patelebot_harness::PI_KNOWN_MCP_TOOL_NAMES
                            .iter()
                            .map(|name| serde_json::json!({
                                "name": name,
                                "description": name,
                                "inputSchema": {"type": "object"},
                            }))
                            .collect::<Vec<_>>()
                    }),
                    _ => serde_json::json!({}),
                };
                let payload = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request.get("id").cloned().unwrap_or(serde_json::Value::Null),
                    "result": result,
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (task, url)
}

/// Pin `HOME`, the fake pi binary, its log/session dirs, and publish the
/// stub MCP the way a real daemon publishes its bind (`run/mcp-url`) so the
/// spawn path resolves through the record instead of the default-bind
/// fallback (which would dial the developer's own live daemon on 7331).
fn setup(tmp: &Path, mcp_url: &str) -> PathBuf {
    let fake = fake_pi();
    let patelebot_home = tmp.join(".patelebot");
    let log = tmp.join("fake-pi.jsonl");
    let session_dir = tmp.join("pi-sessions");
    std::fs::create_dir_all(&patelebot_home).unwrap();
    std::fs::create_dir_all(patelebot_home.join("run")).unwrap();
    std::fs::write(patelebot_home.join("run/mcp-url"), mcp_url).unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    std::env::set_var("HOME", tmp);
    std::env::set_var("PATELEBOT_HOME", &patelebot_home);
    std::env::set_var("PATELEBOT_PI_BIN", &fake);
    std::env::set_var("PATELEBOT_PI_FAKE_LOG", &log);
    std::env::set_var("PATELEBOT_PI_FAKE_SESSION_DIR", &session_dir);
    fake
}

/// Poll `mock`'s outbox until `pred` matches some entry, or panic after
/// `deadline`. Local poll loop (no external notification path exists for a
/// `MockChannel` send) — bounded generously so it never hangs a CI run.
async fn wait_for_outbox<F: Fn(&SendMessage) -> bool>(
    mock: &MockChannel,
    deadline: Duration,
    what: &str,
    pred: F,
) -> SendMessage {
    let start = tokio::time::Instant::now();
    loop {
        if let Some(m) = mock.outbox().await.into_iter().rev().find(|m| pred(m)) {
            return m;
        }
        if start.elapsed() > deadline {
            panic!(
                "timed out waiting for {what}; outbox so far: {:?}",
                mock.outbox().await
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Drive one full hitl pi round trip: spawn a real hitl session (talking to
/// the fake pi), submit a `hitl:bash:manual` turn that triggers a permission
/// reverse-RPC for `bash`, resolve it via `Gateway::resolve_web_selection(token, decision)`
/// — the EXACT machinery an IM inline-button click / a web `[Approve]`/`[Deny]`
/// uses — and assert the fake pi saw the matching verdict and the turn
/// completed with `expect_answer`.
///
/// Held lint: `await_holding_lock` doesn't apply on the `current_thread`
/// runtime this test uses (the task cannot migrate to another OS thread),
/// matching the same allow already used across this crate's other
/// env-mutating integration tests (e.g. `tests/inbound_wiring_test.rs`).
#[allow(clippy::await_holding_lock)]
async fn run_round_trip(decision: &str, expect_answer: &str) {
    let _g = env_lock();
    let home = isolate_home();
    let (_mcp, mcp_url) = start_stub_mcp().await;
    setup(home.path(), &mcp_url);
    let projects_root = home.path().join("projects");
    let default_dir = projects_root.join("default");
    std::fs::create_dir_all(&default_dir).unwrap();
    // Pi sessions resolve their role through the role recipe, so the role
    // file must exist (the claude stream-json path tolerated a missing one).
    let agents = default_dir.join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("helper.md"),
        "---\npi:\n  model: anthropic/pi-good\n  effort: high\n---\nHELPER ROLE BODY\n",
    )
    .unwrap();

    let mock = Arc::new(MockChannel::new());
    let mut channels: HashMap<String, Arc<dyn Channel + Send + Sync>> = HashMap::new();
    channels.insert(
        "mock".to_string(),
        mock.clone() as Arc<dyn Channel + Send + Sync>,
    );

    // Build the gateway EXACTLY the way the composition root
    // (`patelebot-cli`'s `patelebot start`) does via `build_gateway_for_daemon`:
    // the factory + its pi adapter handle are paired, and BOTH are threaded
    // into `DaemonArgs` (`gateway` / `pi_rpc_adapter`) so
    // `run_daemon_with_shutdown`'s post-build wiring reaches the SAME
    // adapter singleton this gateway spawns sessions through.
    let (factory, pi_rpc_handle) = default_adapter_factory_with_pi_handle();
    let gateway = Arc::new(Mutex::new(Gateway::new_with_factory(
        factory,
        "default",
        default_dir,
    )));

    let args = DaemonArgs {
        registry: Some(projects_root),
        max_runtime: Some(Duration::from_secs(15)),
        channels_override: Some(channels),
        gateway: Some(gateway.clone()),
        pi_rpc_adapter: Some(pi_rpc_handle),
        ..Default::default()
    };

    let daemon = tokio::spawn(async move {
        run_daemon_with_shutdown(args, futures::future::pending::<()>()).await
    });

    // Let the daemon's synchronous startup (channel build, `set_pending` /
    // `set_event_sink` / `set_resolver` wiring) run before driving it.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Spawn the hitl session directly on the shared gateway handle — the
    // in-process peer of an IM `/new pi helper hitl` message.
    let spawn_receipt = gateway
        .lock()
        .await
        .handle_text("mock", "chat-1", "alice", "/new pi helper hitl")
        .await
        .expect("spawn hitl session");
    assert!(
        spawn_receipt.iter().any(|r| r.contains("hitl")),
        "spawn receipt should flag hitl: {spawn_receipt:?}"
    );

    // Submit a turn — the fake pi answers with a permission request for
    // `bash` before it will complete the turn. (The trailing token is just
    // bookkeeping for the fake; the verdict follows the resolver's answer.)
    gateway
        .lock()
        .await
        .handle_text("mock", "chat-1", "alice", "hitl:bash:manual")
        .await
        .expect("submit turn");

    // THE PROOF: the permission reverse-RPC reached the gateway's
    // pending-approval machinery and rendered Approve/Deny buttons — this is
    // exactly what the P0-2 fix says never happened before (a silent deny
    // with no prompt).
    let prompt = wait_for_outbox(&mock, Duration::from_secs(10), "the approval prompt", |m| {
        m.options.len() == 2 && m.options.iter().any(|o| o.id == "allow")
    })
    .await;
    assert!(
        prompt.content.contains("bash"),
        "prompt should name the tool: {}",
        prompt.content
    );
    let token = prompt.options[0]
        .data
        .split(':')
        .next()
        .expect("token prefix")
        .to_string();

    // Resolve it through the SAME machinery an IM click / web
    // `POST …/resolve` use — proving approve/deny round-trips, not just that
    // a prompt was rendered.
    gateway
        .lock()
        .await
        .resolve_web_selection(&token, decision)
        .await
        .expect("resolve the pending approval");

    // The turn completed (never killed) with the fake pi's verdict for this
    // decision — deny blocks ONLY the tool call. The focused answer also
    // carries the context echo (`→ slug/sid (role)`), so match on a prefix
    // plus a containment check rather than full equality.
    let answer = wait_for_outbox(
        &mock,
        Duration::from_secs(10),
        "the turn's final answer",
        |m| m.content.starts_with(expect_answer),
    )
    .await;
    assert!(
        answer.content.starts_with(expect_answer),
        "got: {}",
        answer.content
    );
    assert!(
        answer.content.contains("→ default/s1 (helper)"),
        "carries the context echo: {}",
        answer.content
    );

    // The session is still tracked/live — denial never killed it.
    assert_eq!(gateway.lock().await.session_views().len(), 1);

    daemon.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn hitl_permission_approve_allows_the_tool() {
    run_round_trip("allow", "approved:bash").await;
}

#[tokio::test(flavor = "current_thread")]
async fn hitl_permission_deny_blocks_tool_without_killing_turn() {
    run_round_trip("deny", "continued-after-deny:bash").await;
}
