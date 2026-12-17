//! The daemon `mcp.sock` one-shot client + the shared MCP tool-surface accessor.
//!
//! **There is no stdio MCP server and no vendor config registration.** This
//! fork drives pi only, and pi's tool face arrives through the managed-session
//! bridge over `POST /mcp` on the daemon's HTTP surface — there is no global
//! vendor config file for patelebot to write into. What used to live here — the
//! per-vendor config writers and the daemon-start repair pass — is deleted
//! rather than deprecated: a registration path that still runs is a path a
//! stale config will still invoke.
//!
//! What remains:
//!
//! - **`mcp.sock` one-shot client** — [`forward_to_socket`], used by
//!   `patelebot config` to hot-reload the running daemon.
//! - **enrollment credential** — [`enroll_bearer`], the machine-user bearer the
//!   daemon's HTTP `/mcp` surface authenticates hand-started sessions with.
//! - **tool surface accessor** — [`tool_definitions`], for `doctor
//!   --verify-mcp`.

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

use patelebot_core::PatelebotPaths;

/// Single source of truth for the registered tool surface — delegated to
/// [`patelebot_im::mcp::tool_definitions`] (doctor `--verify-mcp` + tests).
pub(crate) fn tool_definitions() -> Vec<Value> {
    patelebot_im::mcp::tool_definitions()
}

/// Open a one-shot connection to the daemon `mcp.sock`, send one
/// JSON-RPC line, and read one response line back.
#[cfg(unix)]
pub(crate) async fn forward_to_socket(socket: &std::path::Path, req: &Value) -> Result<Value> {
    use tokio::io::AsyncWriteExt as _;
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .with_context(|| format!("connect {}", socket.display()))?;
    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    let mut lines = BufReader::new(reader).lines();
    let resp = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow!("mcp.sock closed before responding"))?;
    Ok(serde_json::from_str(&resp)?)
}

#[cfg(not(unix))]
pub(crate) async fn forward_to_socket(_socket: &std::path::Path, _req: &Value) -> Result<Value> {
    Err(anyhow!("mcp.sock forwarding is unix-only"))
}

/// What the daemon's HTTP `/mcp` surface authenticates with: the machine-user
/// ENROLLMENT credential (`patelebot-enroll:<id>:<secret>`), owned by this
/// machine's admin web identity — the same `user:web-api` tag
/// `identity::owner_tag` stamps on anything that console creates, so a
/// hand-started session and the web console are one principal instead of two.
///
/// It replaces the admin web token, which a shared config turned into a
/// machine-wide SHARED identity: every hand-started session authenticated as
/// the same caller, so none could be a delegation parent and none had a
/// project of its own. `ensure_user_credential` is idempotent per owner, so
/// every later daemon restart sees one stable value; minting per call would
/// rewrite the credential on every start.
pub(crate) fn enroll_bearer(paths: &PatelebotPaths) -> Result<String> {
    let owner = patelebot_core::identity::owner_tag(patelebot_core::identity::ADMIN_WEB_ID, true);
    Ok(patelebot_core::enroll::ensure_user_credential(paths, &owner)?.bearer())
}

#[cfg(test)]
mod tests {
    use super::*;
    use patelebot_im::mcp::MCP_PROTOCOL_VERSION;
    use serde_json::json;

    /// Exact set of MCP tool names (6 tools after the 2026-08-31 merge).
    const EXPECTED_TOOL_NAMES: &[&str] = &[
        "agent",
        "agent_read",
        "agent_stop",
        "chat_send_file",
        "pi_agent_status",
        "status",
    ];

    #[test]
    fn tool_definitions_count_matches_spec() {
        assert_eq!(tool_definitions().len(), 6);
        assert_eq!(tool_definitions().len(), EXPECTED_TOOL_NAMES.len());
    }

    #[test]
    fn tool_definitions_exact_set() {
        let tools = tool_definitions();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        let mut expected: Vec<&str> = EXPECTED_TOOL_NAMES.to_vec();
        expected.sort();
        assert_eq!(names, expected);
    }

    #[test]
    fn tool_definitions_have_unique_names_and_object_schemas() {
        let tools = tool_definitions();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 6, "tool names must be unique");
        for tool in &tools {
            // Wire names are BARE — the client namespaces by server key
            // (`mcp__patelebot__agent`); a baked-in prefix doubles up.
            assert!(!tool["name"].as_str().unwrap().starts_with("patelebot__"));
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn handle_initialize_returns_tools_capability() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert!(resp["result"]["capabilities"]["tools"].is_object());
        assert_eq!(resp["result"]["serverInfo"]["name"], "patelebot");
        let instructions = resp["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("image_path"),
            "instructions: {instructions}"
        );
        assert!(instructions.contains("file_path"));
        assert!(instructions.contains("Read"));
        assert!(instructions.contains("<channel"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forward_to_socket_round_trips_one_line() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let tmp = tempfile::TempDir::new().unwrap();
        let socket = tmp.path().join("mcp.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = tokio::io::BufReader::new(reader).lines();
            let req_line = lines.next_line().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(&req_line).unwrap();
            assert_eq!(req["params"]["name"], "chat_send_file");
            let resp = json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "content": [{"type":"text","text":"delivered: queued"}], "isError": false }
            });
            let mut line = serde_json::to_string(&resp).unwrap();
            line.push('\n');
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
        });

        let req = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "chat_send_file", "arguments": { "path": "/x.png" } }
        });
        let resp = forward_to_socket(&socket, &req).await.unwrap();
        assert_eq!(
            resp.pointer("/result/content/0/text")
                .unwrap()
                .as_str()
                .unwrap(),
            "delivered: queued"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handle_tools_list_returns_full_tool_set() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        let mut expected = EXPECTED_TOOL_NAMES.to_vec();
        expected.sort();
        assert_eq!(names, expected);
        for gone in [
            "patelebot__admin_ls",
            "patelebot__admin_change_persona",
            "patelebot__admin_add_tool",
            "patelebot__advise_vote",
            "patelebot__advise_parallel",
            "patelebot__chat_register_bot",
            "patelebot__chat_unregister_bot",
            "patelebot__chat_list_bots",
            "patelebot__chat_lifecycle",
            "patelebot__workflow_show",
            // 2026-07-26 cull: tmux-era pane screenshot (web route stays).
            "screenshot",
            // Pre-rename prefixed wire names — no compat alias.
            "patelebot__status",
            "patelebot__screenshot",
            "patelebot__chat_send_file",
            "session_spawn",
            "session_dispatch",
            "session_collect",
            "session_list",
            "session_stop",
        ] {
            assert!(!names.contains(&gone), "culled tool present: {gone}");
        }
    }

    /// 2026-07-26 cull — a stdio `screenshot` call must fall through to the
    /// protocol core's unknown-tool error (no local renderer path left).
    #[tokio::test]
    async fn handle_tools_call_screenshot_is_unknown_after_cull() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "screenshot",
                "arguments": { "slug": "no-such-slug-xyz", "lines": 5 }
            }
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("unknown tool: screenshot"),
            "expected unknown-tool error, got: {text}"
        );
    }

    #[tokio::test]
    async fn handle_notifications_initialized_returns_no_response() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        assert!(patelebot_im::mcp::handle_request(
            &paths,
            &req,
            &patelebot_im::mcp::ToolFace::full()
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn handle_tools_call_ls_returns_empty_projects_array_for_fresh_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "status", "arguments": {} }
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        let content = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(content).unwrap();
        assert_eq!(parsed["projects"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn handle_tools_call_unknown_tool_returns_iserror_true() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "patelebot__no_such_tool", "arguments": {} }
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        assert_eq!(resp["result"]["isError"], true);
    }

    #[tokio::test]
    async fn ls_succeeds_without_daemon_and_annotates_health() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelebotPaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 72,
            "method": "tools/call",
            "params": { "name": "status", "arguments": {} }
        });
        let resp =
            patelebot_im::mcp::handle_request(&paths, &req, &patelebot_im::mcp::ToolFace::full())
                .await
                .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let content = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(content).unwrap();
        assert_eq!(
            parsed["daemon"]["status"], "unreachable",
            "status must annotate daemon health when daemon is down"
        );
    }
}
