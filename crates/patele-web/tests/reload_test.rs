//! `POST /api/v1/reload` — the settings "重新加载" endpoint (the web peer of
//! Pi's `/reload`): it probes `pi --mode rpc` for `get_available_models` and
//! rewrites `~/.patele/model-catalog.json`, so a model configured in Pi after
//! the last spawn shows up in the web picker without creating a session.

use std::net::SocketAddr;

use patele_core::PatelePaths;
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const ADMIN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelePaths {
    PatelePaths {
        root: root.join(".patele"),
        projects_root: root.join("projects"),
    }
}

async fn spawn(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

/// A fake `pi` binary that answers the RPC `get_available_models` request the
/// reload probe sends (same wire shape Pi emits).
fn write_fake_pi(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("fake-pi");
    let script = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
    except Exception:
        continue
    if req.get("type") != "get_available_models":
        continue
    resp = {
        "id": req.get("id"),
        "type": "response",
        "command": "get_available_models",
        "success": True,
        "data": {
            "models": [
                {
                    "id": "pro-1",
                    "name": "Pro One",
                    "provider": "acme",
                    "reasoning": True,
                    "thinkingLevelMap": {
                        "minimal": None,
                        "low": "low",
                        "medium": None,
                        "high": "high",
                        "max": "max",
                    },
                    "contextWindow": 128000,
                },
                {
                    "id": "chat-1",
                    "name": "",
                    "provider": "acme",
                    "reasoning": False,
                    "contextWindow": 64000,
                },
            ]
        },
    }
    print(json.dumps(resp), flush=True)
    sys.exit(0)
"#;
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[tokio::test]
async fn reload_probes_pi_and_rewrites_the_model_catalog() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let fake = write_fake_pi(tmp.path());

    // Isolated Pi agent dir with a configured default model: reload/GET models
    // must read `defaultProvider` + `defaultModel` from it.
    let agent_dir = tmp.path().join("pi-agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"defaultProvider":"acme","defaultModel":"pro-1","defaultThinkingLevel":"high"}"#,
    )
    .unwrap();

    let previous = std::env::var("PATELE_PI_BIN").ok();
    let previous_bolt = std::env::var("PATELE_PI_BOLT_BIN").ok();
    let previous_agent = std::env::var("PI_CODING_AGENT_DIR").ok();
    std::env::set_var("PATELE_PI_BIN", &fake);
    // Pin pi-bolt to a missing path so only the pi backend is probed here
    // (deterministic on any machine, installed pi-bolt or not).
    std::env::set_var("PATELE_PI_BOLT_BIN", "/nonexistent/patele-pi-bolt-zzz");
    std::env::set_var("PI_CODING_AGENT_DIR", &agent_dir);
    let state = AppState::with_auth(paths.clone(), AuthState::enabled(ADMIN_HEX.into()));
    let addr = spawn(state).await;
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");
    let auth = format!("Bearer patele:{ADMIN_HEX}");

    // Before the reload: Pi has never been observed for this home.
    let before: Value = c
        .get(format!("{base}/api/v1/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let before_pi = before["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["vendor"] == "pi")
        .expect("pi vendor row");
    assert!(
        before_pi["models"].as_array().unwrap().is_empty(),
        "unobserved catalog must start empty: {before}"
    );
    assert_eq!(
        before_pi["default_model"], "acme/pro-1",
        "default model is read from Pi agent settings.json: {before}"
    );

    // A web model switch overrides it until an explicit reload re-reads Pi's
    // config and drops the web pick.
    std::fs::write(
        paths.root.join("web-defaults.json"),
        r#"{"defaults":{"user:web-api|pi":"acme/web-old","user:bob|pi":"acme/pi-bob"}}"#,
    )
    .unwrap();
    let web_picked: Value = c
        .get(format!("{base}/api/v1/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let picked_pi = web_picked["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["vendor"] == "pi")
        .expect("pi vendor row");
    assert_eq!(picked_pi["default_model"], "acme/web-old");

    let resp = c
        .post(format!("{base}/api/v1/reload"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    // Restore the override before asserting so a failure cannot leak it.
    match previous {
        Some(value) => std::env::set_var("PATELE_PI_BIN", value),
        None => std::env::remove_var("PATELE_PI_BIN"),
    }
    match previous_bolt {
        Some(value) => std::env::set_var("PATELE_PI_BOLT_BIN", value),
        None => std::env::remove_var("PATELE_PI_BOLT_BIN"),
    }
    assert_eq!(status, 200, "reload must succeed: {body}");
    assert_eq!(body["reloaded"], true);
    assert_eq!(body["models"], 2);
    assert_eq!(
        body["default_model"], "acme/pro-1",
        "reload reports Pi config's default model: {body}"
    );
    assert!(body["observed_at"].as_str().is_some_and(|s| !s.is_empty()));

    // `GET /api/v1/models` now reports the freshly probed rows.
    let after: Value = c
        .get(format!("{base}/api/v1/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    match previous_agent {
        Some(value) => std::env::set_var("PI_CODING_AGENT_DIR", value),
        None => std::env::remove_var("PI_CODING_AGENT_DIR"),
    }
    let pi = after["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["vendor"] == "pi")
        .expect("pi vendor row");
    let models = pi["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "{pi}");
    assert_eq!(models[0]["id"], "acme/pro-1");
    assert_eq!(models[0]["display_name"], "Pro One");
    assert_eq!(
        models[0]["efforts"],
        json!(["off", "low", "high", "max"]),
        "per-model thinking ladder is preserved through the probe"
    );
    assert_eq!(models[1]["id"], "acme/chat-1");
    assert_eq!(models[1]["display_name"], Value::Null);
    assert!(
        pi["observed_at"].as_str().is_some_and(|s| !s.is_empty()),
        "observed_at must be stamped: {pi}"
    );
    assert_eq!(pi["source"], "Pi RPC get_available_models");
    assert_eq!(
        pi["default_model"], "acme/pro-1",
        "reload re-applies Pi config default after clearing the web override"
    );
    let persisted = std::fs::read_to_string(paths.root.join("web-defaults.json")).unwrap();
    let parsed: Value = serde_json::from_str(&persisted).unwrap();
    assert!(
        parsed["defaults"].get("user:web-api|pi").is_none(),
        "reload cleared the caller's override: {persisted}"
    );
    assert_eq!(
        parsed["defaults"]["user:bob|pi"], "acme/pi-bob",
        "other users' overrides survive the reload: {persisted}"
    );

    // The catalog is persisted in the injected home (the daemon reads it back).
    let raw = std::fs::read_to_string(paths.root.join("model-catalog.json")).unwrap();
    assert!(raw.contains("acme/pro-1"), "{raw}");
}
