//! GitHub #220 — a delegation completion notification reaches a BUSY pi
//! parent at once, as a `steer` riding the turn it is running, exactly the
//! way a human's steer does. It is never parked behind that turn.
//!
//! Parking it made a planner that stayed in one long turn (6h40m in the field
//! report) see none of its hires' completions until the whole turn ended. This
//! drives the REAL `PiRpcAdapter` (via `PATELEBOT_PI_BIN` pointing at the
//! shared deterministic fake `pi`, which holds the first turn PENDING until it
//! is steered) through the gateway's notifier door
//! (`Gateway::submit_to_sid_shared`, the call the delegation notifier makes),
//! and watches the fake's session file: the notification must land in the
//! busy session's history while the first turn is still running, joined to
//! that turn, with nothing left in the parked-input mirror.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use patelebot_harness::{AgentVendor, PermissionMode};
use patelebot_im::daemon::default_adapter_factory_with_pi_handle;
use patelebot_im::gateway::{Gateway, GatewayDeadline};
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

/// The harness fixture every pi test in this workspace shares: a
/// deterministic fake `pi` that speaks the RPC protocol. For this test the
/// `wait-steer` prompt is what matters: the fake parks the turn WITHOUT
/// settling, and only completes it once a `steer` command arrives — so a
/// turn that has not been steered is, structurally, still running.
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
/// `tests/hitl_stream_json_test.rs`: JSON-RPC over `Connection: close`.)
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
    session_dir
}

/// The fake session's history so far: the user messages the fake has taken
/// in (prompt, then any steer), in order. Tolerant of the not-yet-spawned
/// window so poll loops can call it freely.
fn session_history(session_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return Vec::new();
    };
    let file = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"));
    let Some(file) = file else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|doc| doc.get("history")?.as_array().cloned())
        .map(|rows| {
            rows.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Poll the fake's session history until `pred` holds or `within` runs out.
async fn await_history(
    session_dir: &Path,
    within: Duration,
    pred: impl Fn(&[String]) -> bool,
) -> bool {
    let until = Instant::now() + within;
    loop {
        if pred(&session_history(session_dir)) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `await_holding_lock`: the env lock is held across the whole test on
/// purpose — it is what keeps another test in this binary from re-pointing
/// `HOME` / `PATELEBOT_PI_BIN` under a live session.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completion_notification_is_injected_into_a_busy_pi_parent_at_once() {
    let _env = env_lock();
    patelebot_core::tool_surface::disable_tool_surface_bootstrap_for_tests();
    let home = TempDir::new().unwrap();
    let (_mcp, mcp_url) = start_stub_mcp().await;
    // PATELEBOT_HOME wins over HOME in the root resolvers: pin both (setup
    // does it, along with the fake binary and its dirs).
    let session_dir = setup(home.path(), &mcp_url);
    let project_dir = home.path().join("projects").join("alpha");
    std::fs::create_dir_all(&project_dir).unwrap();
    // Pi sessions resolve their role through the role recipe, so the role
    // file must exist (an empty role name is rejected outright).
    let agents = project_dir.join(".claude").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("helper.md"),
        "---\npi:\n  model: anthropic/pi-good\n  effort: high\n---\nHELPER ROLE BODY\n",
    )
    .unwrap();

    let (factory, _pi_rpc) = default_adapter_factory_with_pi_handle();
    let mut gateway = Gateway::new_with_factory(factory, "alpha", &project_dir);
    let sid = gateway
        .create_session_api(
            "alpha".into(),
            "helper".into(),
            AgentVendor::Pi,
            PermissionMode::Skip,
        )
        .await
        .expect("session")
        .sid;
    let gateway = Arc::new(Mutex::new(gateway));

    // The parent is busy: its own long turn is running. The fake holds this
    // turn PENDING until it is steered, so "still running" is structural,
    // not a race against a timer.
    let running_turn = Gateway::submit_web_sid_shared(
        Arc::clone(&gateway),
        &sid,
        "wait-steer".into(),
        "console",
        GatewayDeadline::start(),
    )
    .await
    .expect("the parent's own turn starts");
    let started = Instant::now();
    assert!(
        await_history(&session_dir, Duration::from_secs(10), |rows| rows.len()
            == 1)
        .await,
        "the parent's turn reached the CLI: {:?}",
        session_history(&session_dir)
    );

    // A child finishes: the delegation notifier's own door.
    let notification = "s7 done · pi · turn 1 req-1\nthe verdict";
    let notified_turn = Gateway::submit_to_sid_shared(
        Arc::clone(&gateway),
        &sid,
        notification.into(),
        GatewayDeadline::start(),
    )
    .await
    .expect("the notification is accepted");

    // The fake only settles the first turn once a steer arrives, so the
    // notification landing in the session history IS the proof it was
    // delivered mid-turn: a parked notification would never get here.
    let delivered = await_history(&session_dir, Duration::from_secs(5), |rows| {
        rows.iter().any(|row| row == notification)
    })
    .await;
    assert!(
        delivered,
        "the notification reaches the CLI mid-turn, not after the turn ends \
         (still waiting {:?} after submit): {:?}",
        started.elapsed(),
        session_history(&session_dir)
    );
    assert_eq!(
        notified_turn, running_turn,
        "the notification JOINED the running turn (Injected) instead of reserving a turn of its own"
    );
    let mirror = project_dir
        .join(".patelebot")
        .join("chat")
        .join(&sid)
        .join("deferred-input.json");
    assert!(
        !mirror.exists(),
        "nothing was parked: {:?}",
        std::fs::read_to_string(&mirror).ok()
    );

    for key in [
        "PATELEBOT_PI_FAKE_LOG",
        "PATELEBOT_PI_FAKE_SESSION_DIR",
        "PATELEBOT_PI_BIN",
    ] {
        std::env::remove_var(key);
    }
}
