//! Settings → 控制台 integration: real bash execution, persistent shell state,
//! SSE streaming, interrupt/clear, the 10,000-line bounded history, and the
//! admin-only gate (tenants are denied).

use std::net::SocketAddr;
use std::time::Duration;

use patele_core::tenants::TenantRegistry;
use patele_core::PatelePaths;
use patele_web::{router_with_state, AppState, AuthState};
use serde_json::{json, Value};
use tokio::io::AsyncBufReadExt;
use tokio::net::TcpListener;

const ADMIN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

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

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.bytes().filter(|b| *b == b'\n').count() + usize::from(!text.ends_with('\n'))
    }
}

async fn read_sse_until<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    seen: &mut String,
    needle: &str,
) {
    let _ = tokio::time::timeout(Duration::from_secs(8), async {
        while !seen.contains(needle) {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    seen.push_str(&line);
                    seen.push('\n');
                }
                _ => break,
            }
        }
    })
    .await;
    assert!(
        seen.contains(needle),
        "SSE never contained {needle}: {seen}"
    );
}

async fn snapshot(addr: SocketAddr, auth: Option<&str>) -> Value {
    let mut req = client().get(format!("http://{addr}/api/v1/console"));
    if let Some(auth) = auth {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

async fn exec(addr: SocketAddr, command: &str) -> reqwest::Response {
    client()
        .post(format!("http://{addr}/api/v1/console/exec"))
        .json(&json!({"command": command}))
        .send()
        .await
        .unwrap()
}

/// Poll the snapshot until the newest entry is no longer running (and matches
/// `command`), returning that entry.
async fn wait_entry_done(addr: SocketAddr, command: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snap = snapshot(addr, None).await;
        let entry = snap["entries"]
            .as_array()
            .and_then(|entries| entries.iter().rev().find(|e| e["command"] == command))
            .cloned();
        if let Some(entry) = entry {
            if entry["status"] != "running" {
                return entry;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("command `{command}` did not finish in time; snapshot={snap}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn run(addr: SocketAddr, command: &str) -> Value {
    let resp = exec(addr, command).await;
    assert_eq!(resp.status(), 202, "exec `{command}` accepted");
    wait_entry_done(addr, command).await
}

#[tokio::test]
async fn console_runs_bash_streams_sse_and_bounds_history_to_10k_lines() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let addr = spawn(AppState::new(paths.clone())).await;

    // Initial snapshot: no history, bash as the current OS user, 10k bound.
    let initial = snapshot(addr, None).await;
    assert_eq!(initial["shell"], "bash");
    assert_eq!(initial["max_lines"], 10_000);
    assert_eq!(initial["entries"].as_array().unwrap().len(), 0);
    assert!(!initial["user"].as_str().unwrap_or("").is_empty());

    // Empty commands are rejected before touching the shell.
    let empty = exec(addr, "   \n").await;
    assert_eq!(empty.status(), 400);

    // 1. A simple command runs and its stdout + exit code land in the history.
    let entry = run(addr, "echo console-hello").await;
    assert_eq!(entry["status"], "done");
    assert_eq!(entry["exit_code"], 0);
    assert_eq!(entry["output"], "console-hello\n");

    // 2. The shell process is persistent: `cd`/env survive between commands.
    let cd = run(addr, "cd /tmp && export PATELE_CONSOLE_TEST=kept").await;
    assert_eq!(cd["exit_code"], 0);
    let pwd = run(addr, "pwd").await;
    assert_eq!(pwd["output"], "/tmp\n", "cwd persists across commands");
    let env = run(addr, "echo $PATELE_CONSOLE_TEST").await;
    assert_eq!(env["output"], "kept\n", "env persists across commands");
    // …and a non-zero exit is recorded faithfully.
    let failed = run(addr, "false").await;
    assert_eq!(failed["status"], "done");
    assert_eq!(failed["exit_code"], 1);

    // Commands that read stdin (`cat`, `read`, interactive subshells) get EOF
    // from /dev/null instead of swallowing the framing marker and hanging.
    let cat = run(addr, "cat").await;
    assert_eq!(cat["status"], "done");
    assert_eq!(cat["exit_code"], 0);
    // A syntax error / unmatched quote is reported and the marker still frames
    // the turn (never swallows the sentinel and hangs).
    let bad = run(addr, "echo \"unclosed").await;
    assert_eq!(bad["status"], "done");
    assert_ne!(bad["exit_code"], 0);

    // 2b. Bare `fish` switches the console interpreter (no nested interactive
    //     shell); cwd carries over and fish syntax/status work in chat mode.
    let switched = run(addr, "fish").await;
    assert_eq!(switched["status"], "done");
    assert_eq!(switched["exit_code"], 0);
    assert!(
        switched["output"].as_str().unwrap_or("").contains("fish"),
        "{switched}"
    );
    let snap = snapshot(addr, None).await;
    assert_eq!(snap["shell"], "fish");
    let pwd_fish = run(addr, "pwd").await;
    assert_eq!(pwd_fish["output"], "/tmp\n", "cwd carries into fish");
    let fish_env = run(
        addr,
        "set -x PATELE_FISH_TEST hello; echo $PATELE_FISH_TEST",
    )
    .await;
    assert_eq!(fish_env["output"], "hello\n");
    let fish_fail = run(addr, "false").await;
    assert_eq!(fish_fail["status"], "done");
    assert_eq!(fish_fail["exit_code"], 1);
    let fish_bad = run(addr, "echo \"unclosed").await;
    assert_eq!(fish_bad["status"], "done");
    assert_ne!(fish_bad["exit_code"], 0);
    // Switching back to bash works the same way (and a same-shell switch is a
    // friendly no-op, not a nested shell).
    let back = run(addr, "bash").await;
    assert_eq!(back["exit_code"], 0);
    assert_eq!(snapshot(addr, None).await["shell"], "bash");
    let noop = run(addr, "bash").await;
    assert_eq!(noop["exit_code"], 0);
    assert!(noop["output"].as_str().unwrap_or("").contains("bash"));

    // 3. SSE: snapshot first, then live output/done for a new command.
    let resp = client()
        .get(format!("http://{addr}/api/v1/console/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    use futures::stream::StreamExt;
    let stream = resp
        .bytes_stream()
        .map(|r| r.map_err(std::io::Error::other));
    let reader = tokio_util::io::StreamReader::new(stream);
    let mut lines = tokio::io::BufReader::new(reader).lines();
    let mut seen = String::new();
    read_sse_until(&mut lines, &mut seen, "console-hello").await;
    assert!(
        seen.contains("event: snapshot"),
        "first frame is the full snapshot: {seen}"
    );

    let resp = exec(addr, "echo sse-live").await;
    assert_eq!(resp.status(), 202);
    read_sse_until(&mut lines, &mut seen, "sse-live").await;
    read_sse_until(&mut lines, &mut seen, "event: done").await;
    assert!(seen.contains("\"exit_code\":0"), "{seen}");
    drop(lines);

    // 4. Busy conflict + interrupt: a running command refuses another, and
    //    interrupt cancels it and restarts a fresh shell for the next command.
    let resp = exec(addr, "sleep 10").await;
    assert_eq!(resp.status(), 202);
    let busy = exec(addr, "echo while-busy").await;
    assert_eq!(busy.status(), 409);
    let body: Value = busy.json().await.unwrap();
    assert_eq!(body["code"], "console_busy");
    let interrupt = client()
        .post(format!("http://{addr}/api/v1/console/interrupt"))
        .send()
        .await
        .unwrap();
    assert_eq!(interrupt.status(), 200);
    let body: Value = interrupt.json().await.unwrap();
    assert_eq!(body["interrupted"], true);
    let cancelled = wait_entry_done(addr, "sleep 10").await;
    assert_eq!(cancelled["status"], "cancelled");
    let after = run(addr, "echo after-interrupt").await;
    assert_eq!(after["output"], "after-interrupt\n");

    // 5. Clear wipes the history records (and persists the empty history).
    let cleared = client()
        .post(format!("http://{addr}/api/v1/console/clear"))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), 200);
    let body: Value = cleared.json().await.unwrap();
    assert_eq!(body["cleared"], true);
    let snap = snapshot(addr, None).await;
    assert!(snap["entries"].as_array().unwrap().is_empty());
    let persisted = std::fs::read_to_string(paths.root.join("console-history.json"))
        .expect("history file persisted");
    assert!(!persisted.contains("after-interrupt"), "{persisted}");

    // 6. 10,000-line window: a 10,120-line command keeps exactly the newest
    //    10,000 lines and drops the old head.
    assert_eq!(exec(addr, "seq 1 10120").await.status(), 202);
    let huge = wait_entry_done(addr, "seq 1 10120").await;
    assert_eq!(huge["status"], "done");
    let output = huge["output"].as_str().unwrap();
    assert!(
        line_count(output) <= 10_000,
        "output line count {} exceeds 10k",
        line_count(output)
    );
    assert!(output.ends_with("10120\n"), "newest line kept");
    assert!(!output.contains("\n1\n"), "oldest lines trimmed");
    let snap = snapshot(addr, None).await;
    let total: usize = snap["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| line_count(e["output"].as_str().unwrap_or("")))
        .sum();
    assert!(total <= 10_000, "total snapshot lines {total} <= 10000");

    // History is persisted to disk for reloads / daemon restarts.
    let persisted = std::fs::read_to_string(paths.root.join("console-history.json")).unwrap();
    assert!(persisted.contains("seq 1 10120"), "history file persisted");
}

#[tokio::test]
async fn console_is_admin_only() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();

    let mut reg = TenantRegistry::default();
    let tenant = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let tenant_tok = tenant.web_token.clone();
    let admin_auth = format!("Bearer patele:{ADMIN_HEX}");
    let tenant_auth = format!("Bearer patele:{tenant_tok}");

    let addr = spawn(AppState::with_auth(
        paths,
        AuthState::enabled(ADMIN_HEX.into()),
    ))
    .await;
    let c = client();

    // No token → 401 from the auth layer on EVERY console endpoint.
    for (method, path) in [
        ("GET", "/api/v1/console"),
        ("GET", "/api/v1/console/events"),
        ("POST", "/api/v1/console/exec"),
        ("POST", "/api/v1/console/clear"),
        ("POST", "/api/v1/console/interrupt"),
        ("GET", "/api/v1/console/files"),
        ("GET", "/api/v1/console/file?path=x"),
        ("POST", "/api/v1/console/files/preview"),
        ("GET", "/api/v1/console/files/preview/badticket/x"),
        ("GET", "/api/v1/console/files/download?path=x"),
        ("POST", "/api/v1/console/files/upload?name=x"),
    ] {
        let req = match method {
            "GET" => c.get(format!("http://{addr}{path}")),
            _ => c
                .post(format!("http://{addr}{path}"))
                .json(&json!({"command": "echo nope"})),
        };
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), 401, "unauthenticated {method} {path}");
    }

    // Tenant token → 403 on every console endpoint (bare host shell = RCE).
    for (method, path) in [
        ("GET", "/api/v1/console"),
        ("GET", "/api/v1/console/events"),
        ("POST", "/api/v1/console/exec"),
        ("POST", "/api/v1/console/clear"),
        ("POST", "/api/v1/console/interrupt"),
        ("GET", "/api/v1/console/files"),
        ("GET", "/api/v1/console/file?path=x"),
        ("POST", "/api/v1/console/files/preview"),
        ("GET", "/api/v1/console/files/preview/badticket/x"),
        ("GET", "/api/v1/console/files/download?path=x"),
        ("POST", "/api/v1/console/files/upload?name=x"),
    ] {
        let req = match method {
            "GET" => c.get(format!("http://{addr}{path}")),
            _ if path.ends_with("/files/preview") => c
                .post(format!("http://{addr}{path}"))
                .json(&json!({"path": "x"})),
            _ => c
                .post(format!("http://{addr}{path}"))
                .json(&json!({"command": "echo nope"})),
        };
        let r = req
            .header("Authorization", &tenant_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "tenant denied {method} {path}");
    }

    // Admin token works (without spawning a shell for a read-only snapshot).
    let snap = snapshot(addr, Some(&admin_auth)).await;
    assert_eq!(snap["shell"], "bash");
}

/// Settings → 控制台 files: the browsable root follows the console cwd (`cd`),
/// supports listing/reading, upload (never clobbers), download attachment, and
/// markdown preview — all admin-gated.
#[tokio::test]
async fn console_files_follow_cwd_and_support_upload_download() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let addr = spawn(AppState::new(paths)).await;
    let c = client();

    // A working directory for the console files browser (inside the tempdir).
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("hello.txt"), "hello files\n").unwrap();
    std::fs::write(work.join("readme.md"), "# Console Files\n\nmarkdown body\n").unwrap();

    let cd = run(addr, &format!("cd {}", work.display())).await;
    assert_eq!(cd["exit_code"], 0);

    // Listing follows the cwd tracked from the persistent shell.
    let tree: Value = c
        .get(format!("http://{addr}/api/v1/console/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        tree["root"],
        work.canonicalize().unwrap().to_string_lossy().as_ref()
    );
    let paths_list = tree["paths"].as_array().unwrap();
    assert!(paths_list.iter().any(|p| p == "hello.txt"));
    assert!(paths_list.iter().any(|p| p == "readme.md"));

    // Read one file as text.
    let file: Value = c
        .get(format!("http://{addr}/api/v1/console/file?path=hello.txt"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(file["content"], "hello files\n");
    assert_eq!(file["binary"], false);

    // Download = attachment bytes + Content-Disposition.
    let dl = c
        .get(format!(
            "http://{addr}/api/v1/console/files/download?path=hello.txt"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), 200);
    let disp = dl
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(disp.contains("attachment"), "{disp}");
    assert!(disp.contains("hello.txt"), "{disp}");
    assert_eq!(dl.bytes().await.unwrap().as_ref(), b"hello files\n");

    // Upload from the device; a same-name upload gets a suffix instead of
    // overwriting, and the new file is visible in the tree.
    let up = c
        .post(format!(
            "http://{addr}/api/v1/console/files/upload?name=mobile.txt"
        ))
        .body("from phone")
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    let saved: Value = up.json().await.unwrap();
    assert_eq!(saved["name"], "mobile.txt");
    assert_eq!(saved["path"], "mobile.txt");
    assert_eq!(saved["size"], 10);
    assert_eq!(
        std::fs::read_to_string(work.join("mobile.txt")).unwrap(),
        "from phone"
    );
    let up2 = c
        .post(format!(
            "http://{addr}/api/v1/console/files/upload?name=mobile.txt"
        ))
        .body("second")
        .send()
        .await
        .unwrap();
    assert_eq!(up2.status(), 201);
    let saved2: Value = up2.json().await.unwrap();
    assert_eq!(saved2["name"], "mobile-1.txt");
    assert_eq!(
        std::fs::read_to_string(work.join("mobile.txt")).unwrap(),
        "from phone"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("mobile-1.txt")).unwrap(),
        "second"
    );

    // Private/hidden file names and traversal are refused.
    let hidden = c
        .post(format!(
            "http://{addr}/api/v1/console/files/upload?name=.env"
        ))
        .body("secret")
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 400);
    let traversal = c
        .get(format!(
            "http://{addr}/api/v1/console/files/download?path=../escape"
        ))
        .send()
        .await
        .unwrap();
    assert_ne!(traversal.status(), 200);

    // Markdown preview capability minted for the console scope serves HTML.
    let preview: Value = c
        .post(format!("http://{addr}/api/v1/console/files/preview"))
        .json(&json!({"path": "readme.md"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = preview["url"].as_str().unwrap();
    assert!(url.starts_with("/api/v1/console/files/preview/"), "{url}");
    let rendered = c.get(format!("http://{addr}{url}")).send().await.unwrap();
    assert_eq!(rendered.status(), 200);
    let body = rendered.text().await.unwrap();
    assert!(body.contains("Console Files"), "{body}");
}
