//! End-to-end: a Telegram-shaped chat manages one real Pi session through the
//! full daemon path (MockChannel → Gateway → real PiRpcAdapter against the
//! deterministic fake pi).
//!
//! Flow: `/new` → task → reply → HITL approval (tap allow) → `/stop`.
//! Run twice in a row from CI; must pass deterministically.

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
    std::env::set_var("PATELEBOT_HOME", tmp.path().join(".patelebot"));
    tmp
}

fn fake_pi() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../patelebot-harness/tests/fixtures/pi_rpc/fake_pi.py")
        .canonicalize()
        .unwrap()
}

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

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn e2e_telegram_manages_pi_session() {
    let _g = env_lock();
    let home = isolate_home();
    let (_mcp, mcp_url) = start_stub_mcp().await;
    setup(home.path(), &mcp_url);
    let projects_root = home.path().join("projects");
    let default_dir = projects_root.join("default");
    std::fs::create_dir_all(&default_dir).unwrap();
    let agents = default_dir.join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("helper.md"),
        "---\npi:\n  model: anthropic/pi-good\n  effort: high\n---\nHELPER ROLE BODY\n",
    )
    .unwrap();

    // Telegram-shaped channel: same Channel contract the real TelegramChannel
    // implements (inline buttons enabled), backed by MockChannel for assertions.
    let mock = Arc::new(MockChannel::new().with_name("telegram"));
    let mut channels: HashMap<String, Arc<dyn Channel + Send + Sync>> = HashMap::new();
    channels.insert(
        "telegram".to_string(),
        mock.clone() as Arc<dyn Channel + Send + Sync>,
    );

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
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 1) /new pi helper
    let receipt = gateway
        .lock()
        .await
        .handle_text("telegram", "chat-1", "alice", "/new pi helper")
        .await
        .expect("spawn session");
    let sid = receipt
        .iter()
        .find_map(|line| line.split_whitespace().nth(2))
        .expect("receipt carries sid")
        .trim_end_matches(',')
        .to_string();
    assert!(sid.starts_with('s'), "unexpected sid in {receipt:?}");

    // 2) task → reply
    gateway
        .lock()
        .await
        .handle_text("telegram", "chat-1", "alice", "hello")
        .await
        .expect("submit turn");
    let answer = wait_for_outbox(&mock, Duration::from_secs(10), "task answer", |m| {
        m.content.starts_with("answer:hello")
    })
    .await;
    assert!(answer.content.starts_with("answer:hello"));

    // 3) HITL approval → allow
    gateway
        .lock()
        .await
        .handle_text("telegram", "chat-1", "alice", "hitl:bash:manual")
        .await
        .expect("submit hitl turn");
    let prompt = wait_for_outbox(&mock, Duration::from_secs(10), "approval prompt", |m| {
        m.options.len() == 2 && m.options.iter().any(|o| o.id == "allow")
    })
    .await;
    assert!(prompt.content.contains("bash"));
    let token = prompt.options[0]
        .data
        .split(':')
        .next()
        .expect("token prefix")
        .to_string();
    gateway
        .lock()
        .await
        .resolve_web_selection(&token, "allow")
        .await
        .expect("resolve approval");
    let approved = wait_for_outbox(&mock, Duration::from_secs(10), "approved turn", |m| {
        m.content.starts_with("approved:bash")
    })
    .await;
    assert!(approved.content.starts_with("approved:bash"));

    // 4) /stop <sid> destroys the session through the shared entry point.
    let stopped = Gateway::handle_message_shared(
        gateway.clone(),
        "telegram",
        "chat-1",
        "alice",
        None,
        "m-stop",
        &format!("/stop {sid}"),
        &[],
        None,
    )
    .await
    .expect("stop command accepted");
    assert!(
        stopped
            .iter()
            .any(|r| r.to_lowercase().contains("stop") || r.contains(&sid)),
        "unexpected stop receipt: {stopped:?}"
    );

    daemon.abort();
}
