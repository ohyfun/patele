use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

use patelebot_core::{bootstrap_project, disable_tool_surface_bootstrap_for_tests, PatelebotPaths};
use patelebot_web::{router_with_state, AppState};
use reqwest::header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH};
use serde_json::{json, Value};
use tokio::net::TcpListener;

async fn spawn(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router_with_state(state))
            .await
            .unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

fn append_event(paths: &PatelebotPaths, slug: &str, event: Value) {
    let path = paths.progress_jsonl(slug);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{}", serde_json::to_string(&event).unwrap()).unwrap();
}

async fn stable_snapshot(
    client: &reqwest::Client,
    url: &str,
) -> (String, Value, reqwest::StatusCode) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let response = client.get(url).send().await.unwrap();
            let status = response.status();
            let etag = response
                .headers()
                .get(ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            if etag.is_some() {
                assert_eq!(response.headers()[CACHE_CONTROL], "private, no-cache");
            }
            let body = response.json::<Value>().await.unwrap();
            if let Some(etag) = etag {
                return (etag, body, status);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("projection hydration reaches a stable snapshot")
}

#[tokio::test]
async fn projects_etag_tracks_projection_ingest() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let patelebot_home = tmp.path().join("patelebot-home");
    let projects_root = tmp.path().join("projects");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&patelebot_home).unwrap();
    std::fs::create_dir_all(&projects_root).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("PATELEBOT_HOME", &patelebot_home);

    let paths = PatelebotPaths {
        root: patelebot_home,
        projects_root,
    };
    disable_tool_surface_bootstrap_for_tests();
    bootstrap_project(&paths, "demo", "snapshot etag test", "dev").unwrap();

    let state = AppState::new(paths.clone());
    assert_eq!(
        state.progress_projection.snapshot_version(),
        None,
        "warming projection must not publish a stable version"
    );
    let addr = spawn(state).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let projects_url = format!("http://{addr}/api/v1/projects");

    let (projects_etag, projects_body, projects_code) =
        stable_snapshot(&client, &projects_url).await;
    assert_eq!(projects_code, 200);
    let projects_version = projects_body[0]["version"].as_u64().unwrap();

    let projects_not_modified = client
        .get(&projects_url)
        .header(IF_NONE_MATCH, &projects_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(projects_not_modified.status(), 304);
    assert_eq!(projects_not_modified.headers()[ETAG], projects_etag);
    assert_eq!(
        projects_not_modified.headers()[CACHE_CONTROL],
        "private, no-cache"
    );
    assert!(projects_not_modified.bytes().await.unwrap().is_empty());

    for candidate in [
        format!("W/{projects_etag}"),
        format!("\"unrelated\", W/{projects_etag}"),
    ] {
        let response = client
            .get(&projects_url)
            .header(IF_NONE_MATCH, candidate)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 304);
        assert_eq!(response.headers()[ETAG], projects_etag.as_str());
        assert_eq!(response.headers()[CACHE_CONTROL], "private, no-cache");
        assert!(response.bytes().await.unwrap().is_empty());
    }

    let response = client
        .get(&projects_url)
        .header(IF_NONE_MATCH, "W/\"not-this-one\", \"nor-this-one\"")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[ETAG], projects_etag.as_str());
    assert_eq!(response.headers()[CACHE_CONTROL], "private, no-cache");
    assert!(!response.bytes().await.unwrap().is_empty());

    append_event(
        &paths,
        "demo",
        json!({"event": "agent_done", "cost_usd": 1.0, "vendor": "claude"}),
    );

    let changed_projects = client
        .get(&projects_url)
        .header(IF_NONE_MATCH, &projects_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(changed_projects.status(), 200);
    assert_eq!(
        changed_projects.headers()[CACHE_CONTROL],
        "private, no-cache"
    );
    assert_ne!(changed_projects.headers()[ETAG], projects_etag);
    let changed_projects_body = changed_projects.json::<Value>().await.unwrap();
    let changed_version = changed_projects_body[0]["version"].as_u64().unwrap();
    assert!(changed_version > projects_version);
}
