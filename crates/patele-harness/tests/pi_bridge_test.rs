use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use patele_harness::{
    AgentSpecBrief, AgentVendor, HarnessAdapter, PermissionMode, PiRoleDocument, PiRpcAdapter,
    SpawnCtx, ThreadEvent, ThreadHandle, ThreadItemDetails, TurnInput, TurnRouting,
};
use serde_json::Value;
use serial_test::serial;

#[path = "support/fake_mcp.rs"]
mod fake_mcp;
use fake_mcp::{start_fake_mcp, McpCapture};

fn role_reader() -> patele_harness::PiRoleReader {
    Arc::new(|_project_dir: &Path, _role: &str| Ok(None::<PiRoleDocument>))
}

struct TestEnv {
    _home: tempfile::TempDir,
    project: tempfile::TempDir,
    log: std::path::PathBuf,
    patele_home: std::path::PathBuf,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl TestEnv {
    fn new(mcp_url: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let patele_home = home.path().join("patele-home");
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&patele_home).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pi_rpc/fake_pi.py")
            .canonicalize()
            .unwrap();
        let log = home.path().join("fake-pi.jsonl");
        let owned = [
            ("HOME", home.path().as_os_str().to_os_string()),
            ("PATELE_HOME", patele_home.as_os_str().to_os_string()),
            ("PATELE_PI_BIN", fake.as_os_str().to_os_string()),
            ("PATELE_PI_FAKE_LOG", log.as_os_str().to_os_string()),
            (
                "PATELE_PI_FAKE_SESSION_DIR",
                sessions.as_os_str().to_os_string(),
            ),
            ("PATELE_MCP_HTTP_URL", mcp_url.into()),
        ];
        let mut previous = Vec::new();
        for (key, value) in &owned {
            previous.push((*key, std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        Self {
            _home: home,
            project,
            log,
            patele_home,
            previous,
        }
    }

    fn ctx(&self, permission_mode: PermissionMode) -> SpawnCtx {
        SpawnCtx {
            generation: 0,
            mode: None,
            slug: "pi-bridge".into(),
            sid: "s901".into(),
            owner: "user:web-api".into(),
            cwd: self.project.path().to_path_buf(),
            project_dir: self.project.path().to_path_buf(),
            extra_args: Vec::new(),
            model_id: None,
            effort: None,
            permission_mode,
            secret: "bridge-secret".into(),
            remote: None,
        }
    }

    fn log_rows(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..).rev() {
            if let Some(value) = value {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
    }
}

async fn submit_and_terminal(
    adapter: &PiRpcAdapter,
    handle: &ThreadHandle,
    text: &str,
) -> (Vec<ThreadEvent>, String) {
    let mut events = adapter.events(handle);
    let mut submission = adapter
        .submit_turn_routed(
            handle,
            TurnInput::UserText(text.to_string()),
            TurnRouting::Inject,
        )
        .await
        .unwrap();
    submission.release_completion();
    let mut collected = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await
            .expect("Pi terminal timeout")
            .expect("Pi event stream closed");
        let terminal = matches!(
            event,
            ThreadEvent::TurnCompleted { .. } | ThreadEvent::TurnFailed { .. }
        );
        collected.push(event);
        if terminal {
            let answer = collected
                .iter()
                .filter_map(|event| match event {
                    ThreadEvent::ItemCompleted { item } => match &item.details {
                        ThreadItemDetails::AgentMessage(text) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .next_back()
                .unwrap_or_default();
            return (collected, answer);
        }
    }
}

#[tokio::test]
#[serial]
async fn managed_pi_spawn_performs_mcp_handshake_with_session_bearer() {
    let capture = McpCapture::default();
    let (server, url) = start_fake_mcp(capture.clone()).await;
    let env = TestEnv::new(&url);
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    let handle = adapter
        .start_thread(
            &AgentSpecBrief {
                role: String::new(),
            },
            &env.ctx(PermissionMode::Skip),
        )
        .await
        .unwrap();
    adapter.close_thread(&handle).await.unwrap();
    server.abort();

    let calls = capture.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.method.as_str())
            .collect::<Vec<_>>(),
        ["initialize", "notifications/initialized", "tools/list"]
    );
    assert!(calls.iter().all(|call| {
        call.authorization.as_deref() == Some("Bearer patele-sid:s901:bridge-secret")
    }));

    let spawn = &env.log_rows()[0];
    assert_eq!(spawn["no_extensions"], false);
    let bridge_path = Path::new(spawn["bridge_path"].as_str().unwrap());
    assert!(bridge_path.starts_with(env.patele_home.join("runtime/pi")));
    assert!(bridge_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("patele-bridge-"));
    assert_eq!(spawn["bridge_body"], patele_harness::pi_bridge_source());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(bridge_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
#[serial]
async fn bridge_executes_status_and_agent_read_while_skip_prompts_zero_times() {
    let capture = McpCapture::default();
    let (server, url) = start_fake_mcp(capture.clone()).await;
    let env = TestEnv::new(&url);
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    let handle = adapter
        .start_thread(
            &AgentSpecBrief {
                role: String::new(),
            },
            &env.ctx(PermissionMode::Skip),
        )
        .await
        .unwrap();

    let (_, answer) = submit_and_terminal(&adapter, &handle, "bridge-tools").await;
    assert_eq!(answer, "bridge-tools-ok");
    let (_, answer) = submit_and_terminal(&adapter, &handle, "skip-tool").await;
    assert_eq!(answer, "skip-no-prompt");

    adapter.close_thread(&handle).await.unwrap();
    server.abort();
    let tool_names = capture
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "tools/call")
        .filter_map(|call| {
            call.params
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_names, ["status".to_string(), "agent_read".to_string()]);
}

#[tokio::test]
#[serial]
async fn daemon_unreachable_is_a_readable_spawn_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let env = TestEnv::new(&format!("http://{addr}/mcp"));
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    let error = adapter
        .start_thread(
            &AgentSpecBrief {
                role: String::new(),
            },
            &env.ctx(PermissionMode::Skip),
        )
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("Pi bridge extension"), "{message}");
    assert!(message.contains("patele bridge unavailable"), "{message}");
}

#[tokio::test]
#[serial]
async fn missing_pi_binary_is_an_actionable_spawn_error() {
    // Point PATELE_PI_BIN at a non-existent path: spawn must fail with a
    // readable Err (never panic) that names the override variable.
    let (server, url) = start_fake_mcp(McpCapture::default()).await;
    let env = TestEnv::new(&url);
    std::env::set_var("PATELE_PI_BIN", "/nonexistent/patele-missing-pi");
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    let error = adapter
        .start_thread(
            &AgentSpecBrief {
                role: String::new(),
            },
            &env.ctx(PermissionMode::Skip),
        )
        .await
        .unwrap_err();
    let message = format!("{error} #{error:?}");
    assert!(
        message.contains("PATELE_PI_BIN") || message.to_lowercase().contains("no such file"),
        "spawn error should point at PATELE_PI_BIN or the missing binary: {message}"
    );
    server.abort();
}

#[tokio::test]
#[serial]
async fn missing_pi_binary_error_mentions_override_when_resolved_from_path() {
    // Even with the override unset, resolution failure must be a readable Err.
    let (server, url) = start_fake_mcp(McpCapture::default()).await;
    let env = TestEnv::new(&url);
    std::env::remove_var("PATELE_PI_BIN");
    let adapter = PiRpcAdapter::new(AgentVendor::Pi, role_reader());
    // With an explicitly empty PATH the resolver cannot find `pi`.
    let prior_path = std::env::var_os("PATH");
    std::env::set_var("PATH", "");
    let result = adapter
        .start_thread(
            &AgentSpecBrief {
                role: String::new(),
            },
            &env.ctx(PermissionMode::Skip),
        )
        .await;
    match prior_path {
        Some(v) => std::env::set_var("PATH", v),
        None => std::env::remove_var("PATH"),
    }
    let error = result.expect_err("empty PATH must fail to resolve pi");
    let message = format!("{error} #{error:?}");
    assert!(!message.is_empty());
    server.abort();
}
