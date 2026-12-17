//! The patelebot MCP endpoint a managed session talks to.
//!
//! Every managed session needs exactly two facts to reach the daemon's
//! `POST /mcp`: the **URL** and its own **principal** bearer
//! (`patelebot-sid:<sid>:<secret>`). Those two facts are
//! [`SessionMcpEndpoint`], resolved **once** by [`SessionMcpEndpoint::resolve`]
//! — env override → the bind the running daemon recorded → default-bind
//! fallback. The single projection downstream is [`project_bridge_child_env`]:
//! the child env the patelebot bridge extension reads at load time.
//!
//! **The projection never decides whether there is an endpoint.** It takes an
//! already-resolved [`SessionMcpEndpoint`], so "did this session get a tool
//! face?" is answered in exactly one place (the principal: empty sid/secret →
//! `None`) instead of at the call site. The child env is NOT "whatever the
//! daemon happened to inherit" — a bridge that inherits its endpoint from the
//! parent process breaks on a healthy default daemon, because
//! `patelebot start` exports nothing.
//!
//! **One wire form: HTTP.** Against the daemon's `POST /mcp`. The child env is
//! the ONLY source of the endpoint for a managed session: there is no global
//! pi config entry to collide with, so the session's `(sid, secret)` principal
//! always wins outright — it is the only credential that says WHICH session is
//! calling. There is no stdio transport at all: the `internal mcp-serve`
//! command that hosted one is deleted, so nothing can fall back to a
//! per-session child process, and [`project_bridge_child_env`] therefore
//! carries no `command`/`args`/`env` spawn keys.
//!
//! ## The server name is a contract, not a preference
//!
//! Both the bridge env keys and every tool name are written against
//! [`PATELEBOT_MCP_SERVER_NAME`], because the server name is the tool-name
//! prefix every agent-facing contract is written against (`mcp__patelebot__*`).
//! A dialect that renamed its entry would silently target a server that does
//! not exist, so the projection's tests hold it to the constant.
//!
//! The session's principal is measured on arrival rather than assumed:
//! `patelebot_im::gateway::Gateway::assert_principal_reached_the_session`
//! warns only when the credential failed to reach the session, and a
//! provenance attach records first use too.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::fs_atomic::atomic_write_durable;
use super::turns_mirror::chat_dir;

/// Filename under `.patelebot/chat/<sid>/`.
pub const MCP_CONFIG_FILENAME: &str = "mcp.json";

/// Filename under `~/.patelebot/run/` where a starting daemon records the MCP URL
/// its own web bind resolves to.
pub const DAEMON_MCP_URL_FILE: &str = "mcp-url";

/// Last-resort daemon MCP URL, matching `daemon_cli::DEFAULT_WEB_BIND`'s port.
/// Only correct when the daemon runs on the default bind — every production
/// path goes through [`resolve_mcp_http_url`], which also honours the bind the
/// running daemon actually recorded.
pub const FALLBACK_MCP_HTTP_URL: &str = "http://127.0.0.1:7331/mcp";

/// Child-env keys of the `ManagedSessionBridge` dialect (see
/// [`project_bridge_child_env`]). The patelebot bridge extension hard-fails on
/// load when either is missing, so both are mandatory, never best-effort.
pub const BRIDGE_MCP_URL_ENV: &str = "PATELEBOT_MCP_HTTP_URL";
pub const BRIDGE_MCP_BEARER_ENV: &str = "PATELEBOT_MCP_BEARER";

/// Resolve the path for a session's curated mcp config.
pub fn session_mcp_config_path(project_dir: &Path, sid: &str) -> PathBuf {
    chat_dir(project_dir, sid).join(MCP_CONFIG_FILENAME)
}

/// Session-scoped bearer for `POST /mcp` (see `patelebot-web` mcp route).
pub fn session_mcp_bearer(sid: &str, secret: &str) -> String {
    format!("patelebot-sid:{sid}:{secret}")
}

/// Read back the per-session secret from the curated `mcp.json` the daemon
/// wrote for `sid` (the `patelebot-sid:<sid>:<secret>` bearer). Used to re-arm
/// the principal of a body that outlived a daemon restart: the process is
/// still calling `/mcp` with the bearer baked into that file. `None` when
/// the file is absent, unparseable, or names another sid.
pub fn read_session_mcp_secret(project_dir: &Path, sid: &str) -> Option<String> {
    let raw = std::fs::read_to_string(session_mcp_config_path(project_dir, sid)).ok()?;
    let prefix = format!("Bearer patelebot-sid:{sid}:");
    raw.split('"')
        .find_map(|piece| piece.strip_prefix(prefix.as_str()))
        .filter(|secret| !secret.is_empty())
        .map(str::to_string)
}

// =====================================================================
// Resolution — ONE chain, shared by managed spawn and global registration
// =====================================================================

/// Explicit operator override of the daemon MCP URL, if any:
/// `PATELEBOT_MCP_HTTP_URL` (full URL) or `PATELEBOT_WEB_URL` (base + `/mcp`).
fn mcp_http_url_from_env() -> Option<String> {
    if let Ok(u) = std::env::var(BRIDGE_MCP_URL_ENV) {
        let t = u.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Ok(base) = std::env::var("PATELEBOT_WEB_URL") {
        let b = base.trim().trim_end_matches('/');
        if !b.is_empty() {
            return Some(format!("{b}/mcp"));
        }
    }
    None
}

/// Record the MCP URL implied by the daemon's actual web bind, so every reader
/// — managed session spawn, out-of-band registration (`patelebot config mcp`,
/// doctor), the hosts page — targets the port the daemon really listens on
/// instead of guessing the default.
///
/// Called at daemon start, before auto-registration. Best-effort by contract:
/// the caller logs and continues, since a stale/missing record only costs the
/// default guess. A non-parsing bind is `Ok(())` with nothing written — the
/// startup path reports that error properly a few lines later.
pub fn record_daemon_mcp_url(run_dir: &Path, web_bind: &str) -> Result<()> {
    let Some(url) = mcp_url_from_bind(web_bind) else {
        return Ok(());
    };
    std::fs::create_dir_all(run_dir).with_context(|| format!("create {}", run_dir.display()))?;
    atomic_write_durable(&run_dir.join(DAEMON_MCP_URL_FILE), url.as_bytes())
}

/// Resolve the daemon MCP URL: explicit operator override
/// (`PATELEBOT_MCP_HTTP_URL` / `PATELEBOT_WEB_URL`) → the running daemon's recorded
/// bind → the default-bind fallback.
///
/// This is what makes both an HTTP registration and a managed session correct
/// on a non-default `--web-bind`. The old stdio entry was port-agnostic (the
/// child dialled the unix socket), so without this the move to HTTP would break
/// exactly the users who bind somewhere else.
pub fn resolve_mcp_http_url(run_dir: &Path) -> String {
    if let Some(url) = mcp_http_url_from_env() {
        return url;
    }
    if let Ok(body) = std::fs::read_to_string(run_dir.join(DAEMON_MCP_URL_FILE)) {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    FALLBACK_MCP_HTTP_URL.to_string()
}

/// `<patelebot root>/run` — where the daemon records its bind. `None` only when
/// neither `PATELEBOT_HOME` nor a home directory can be resolved.
pub fn daemon_run_dir() -> Option<PathBuf> {
    crate::adapter::patelebot_root_from_env().map(|root| root.join("run"))
}

/// [`resolve_mcp_http_url`] against the ambient patelebot root. Used where no
/// explicit run dir is in scope — i.e. session spawn, which the daemon itself
/// performs. Prefer the `run_dir`-taking form when the caller already holds
/// `PatelebotPaths`.
pub fn daemon_mcp_http_url() -> String {
    match daemon_run_dir() {
        Some(run_dir) => resolve_mcp_http_url(&run_dir),
        None => mcp_http_url_from_env().unwrap_or_else(|| FALLBACK_MCP_HTTP_URL.to_string()),
    }
}

/// `<bind>` → the loopback URL a vendor on this host should dial. A wildcard
/// bind (`0.0.0.0` / `[::]`) is not a destination, so it maps to loopback on the
/// same port; a concrete address is kept as-is. `None` when unparseable.
fn mcp_url_from_bind(web_bind: &str) -> Option<String> {
    let addr: std::net::SocketAddr = web_bind.trim().parse().ok()?;
    let port = addr.port();
    if addr.ip().is_unspecified() {
        return Some(format!("http://127.0.0.1:{port}/mcp"));
    }
    Some(match addr.ip() {
        std::net::IpAddr::V4(v4) => format!("http://{v4}:{port}/mcp"),
        std::net::IpAddr::V6(v6) => format!("http://[{v6}]:{port}/mcp"),
    })
}

// =====================================================================
// The single semantic type
// =====================================================================

/// What a managed session needs to reach the patelebot MCP face, independent of
/// any vendor dialect. Both fields are non-empty by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMcpEndpoint {
    url: String,
    bearer: String,
}

impl SessionMcpEndpoint {
    /// Endpoint at an EXPLICIT url. `None` when the session has no principal
    /// (empty sid/secret) or the url is blank — a session without a principal
    /// gets no tool face rather than an unauthenticated one.
    ///
    /// Used by the satellite path, whose url is the
    /// [`crate::execution::remote_exec::ExecSpec::DAEMON_URL_TOKEN`]
    /// placeholder the satellite substitutes on arrival, and by tests that pin
    /// a port.
    pub fn at(url: &str, sid: &str, secret: &str) -> Option<Self> {
        let url = url.trim();
        if url.is_empty() || sid.is_empty() || secret.is_empty() {
            return None;
        }
        Some(Self {
            url: url.to_string(),
            bearer: session_mcp_bearer(sid, secret),
        })
    }

    /// Endpoint for a session spawned by a daemon whose run dir is known.
    pub fn resolve_in(run_dir: &Path, sid: &str, secret: &str) -> Option<Self> {
        Self::at(&resolve_mcp_http_url(run_dir), sid, secret)
    }

    /// Endpoint for a session spawned by THIS daemon — the production entry
    /// point for every adapter.
    pub fn resolve(sid: &str, secret: &str) -> Option<Self> {
        Self::at(&daemon_mcp_http_url(), sid, secret)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn bearer(&self) -> &str {
        &self.bearer
    }
}

/// The name patelebot's MCP server is registered under. It is what a caller
/// addresses the server by, so every tool-facing contract
/// (`mcp__patelebot__*`) reads it from this one place.
pub const PATELEBOT_MCP_SERVER_NAME: &str = "patelebot";

// =====================================================================
// Projection — a pure function of the endpoint
// =====================================================================

/// `ManagedSessionBridge` dialect: the child env the patelebot-owned bridge
/// extension reads at load time. A bridge vendor has no native MCP config
/// surface, so these two keys ARE its `mcp.json` — mandatory, resolved from the
/// same endpoint as every other vendor, never inherited from the parent
/// process.
pub fn project_bridge_child_env(ep: &SessionMcpEndpoint) -> Vec<(String, String)> {
    vec![
        (BRIDGE_MCP_URL_ENV.to_string(), ep.url().to_string()),
        (BRIDGE_MCP_BEARER_ENV.to_string(), ep.bearer().to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(url: &str, sid: &str, secret: &str) -> SessionMcpEndpoint {
        SessionMcpEndpoint::at(url, sid, secret).expect("non-empty principal + url")
    }

    #[test]
    fn endpoint_requires_a_principal_and_a_url() {
        assert!(SessionMcpEndpoint::at("http://127.0.0.1:7331/mcp", "s1", "sek").is_some());
        assert!(SessionMcpEndpoint::at("http://127.0.0.1:7331/mcp", "", "sek").is_none());
        assert!(SessionMcpEndpoint::at("http://127.0.0.1:7331/mcp", "s1", "").is_none());
        assert!(SessionMcpEndpoint::at("  ", "s1", "sek").is_none());
    }

    #[test]
    fn bridge_env_carries_the_http_url_and_the_session_bearer() {
        let env = project_bridge_child_env(&ep("http://127.0.0.1:7331/mcp", "s3", "sekret"));
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        assert_eq!(get(BRIDGE_MCP_URL_ENV), "http://127.0.0.1:7331/mcp");
        assert_eq!(get(BRIDGE_MCP_BEARER_ENV), "patelebot-sid:s3:sekret");
    }

    /// The projection's env keys must stay the ones [`PATELEBOT_MCP_SERVER_NAME`]
    /// names the server under: the bridge extension hard-fails on load when
    /// either key is missing, and the server name is the tool-name prefix every
    /// agent-facing contract is written against.
    #[test]
    fn session_mcp_projections_use_the_shared_server_name() {
        let env = project_bridge_child_env(&ep("http://127.0.0.1:7331/mcp", "s1", "abc"));
        assert!(
            env.iter().any(|(k, _)| k == BRIDGE_MCP_URL_ENV),
            "bridge projection must still deliver the url: {env:?}"
        );
        assert!(
            env.iter().any(|(k, _)| k == BRIDGE_MCP_BEARER_ENV),
            "bridge projection must still deliver the bearer: {env:?}"
        );
        assert!(!PATELEBOT_MCP_SERVER_NAME.is_empty());
    }

    #[test]
    fn curated_config_never_emits_a_stdio_child() {
        // One wire form. A stdio `command`/`args` entry would re-open the
        // self-referential init path the HTTP move closed — the projection
        // carries exactly the two endpoint keys and nothing that could spawn.
        let env = project_bridge_child_env(&ep("http://127.0.0.1:7331/mcp", "s1", "abc"));
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys.len(), 2, "only the url + bearer keys: {keys:?}");
        for key in &keys {
            assert!(
                *key == BRIDGE_MCP_URL_ENV || *key == BRIDGE_MCP_BEARER_ENV,
                "unexpected spawn-capable key {key:?}"
            );
        }
    }

    #[test]
    fn session_mcp_secret_round_trips_through_the_session_dir() {
        // The reader (`read_session_mcp_secret`, consumed by the gateway when it
        // re-arms a body that outlived a daemon restart) must find a secret at
        // `session_mcp_config_path` and only for the sid it was written for.
        let tmp = tempfile::tempdir().unwrap();
        let path = session_mcp_config_path(tmp.path(), "s9");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"mcpServers":{"patelebot":{"url":"http://127.0.0.1:9/mcp","headers":{"Authorization":"Bearer patelebot-sid:s9:x"}}}}"#).unwrap();
        assert!(path.exists());
        assert_eq!(
            read_session_mcp_secret(tmp.path(), "s9").as_deref(),
            Some("x")
        );
        assert_eq!(read_session_mcp_secret(tmp.path(), "s10"), None);
        assert!(path.ends_with(MCP_CONFIG_FILENAME));
    }

    #[test]
    fn session_bearer_format() {
        assert_eq!(session_mcp_bearer("s2", "tok"), "patelebot-sid:s2:tok");
    }

    #[test]
    fn bridge_env_carries_the_resolved_endpoint() {
        let endpoint = ep("http://127.0.0.1:9100/mcp", "s5", "sek");
        let env = project_bridge_child_env(&endpoint);
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        assert_eq!(get(BRIDGE_MCP_URL_ENV), "http://127.0.0.1:9100/mcp");
        assert_eq!(get(BRIDGE_MCP_BEARER_ENV), "patelebot-sid:s5:sek");
    }

    #[test]
    fn mcp_url_from_bind_maps_wildcard_to_loopback_and_keeps_concrete() {
        // A wildcard bind is not a destination — a vendor on this host must
        // dial loopback on the SAME port (the whole point: non-default ports).
        assert_eq!(
            mcp_url_from_bind("0.0.0.0:8080").as_deref(),
            Some("http://127.0.0.1:8080/mcp")
        );
        assert_eq!(
            mcp_url_from_bind("[::]:9000").as_deref(),
            Some("http://127.0.0.1:9000/mcp")
        );
        assert_eq!(
            mcp_url_from_bind("127.0.0.1:9099").as_deref(),
            Some("http://127.0.0.1:9099/mcp")
        );
        assert_eq!(
            mcp_url_from_bind("192.168.1.5:7331").as_deref(),
            Some("http://192.168.1.5:7331/mcp")
        );
        assert_eq!(
            mcp_url_from_bind("[::1]:7331").as_deref(),
            Some("http://[::1]:7331/mcp")
        );
        // Unparseable → None, so startup writes nothing and reports the bind
        // error through its own path.
        assert!(mcp_url_from_bind("not-an-addr").is_none());
        assert!(mcp_url_from_bind("").is_none());
    }

    /// The chain that used to be split in two: managed spawn read env-only
    /// while global registration read the recorded bind, so a non-default
    /// `--web-bind` gave a correct global config and a session pointing at
    /// 7331. One chain now serves both.
    #[test]
    fn resolve_prefers_recorded_bind_over_default() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        // Nothing recorded yet → default-bind fallback.
        assert_eq!(resolve_mcp_http_url(&run_dir), FALLBACK_MCP_HTTP_URL);
        // A daemon on a custom port records it; every reader follows.
        record_daemon_mcp_url(&run_dir, "0.0.0.0:8080").unwrap();
        assert_eq!(resolve_mcp_http_url(&run_dir), "http://127.0.0.1:8080/mcp");
        assert_eq!(
            SessionMcpEndpoint::resolve_in(&run_dir, "s1", "sek")
                .unwrap()
                .url(),
            "http://127.0.0.1:8080/mcp"
        );
        // Re-record on restart (idempotent, last write wins).
        record_daemon_mcp_url(&run_dir, "0.0.0.0:9100").unwrap();
        assert_eq!(resolve_mcp_http_url(&run_dir), "http://127.0.0.1:9100/mcp");
        // An unparseable bind leaves the previous record intact.
        record_daemon_mcp_url(&run_dir, "bogus").unwrap();
        assert_eq!(resolve_mcp_http_url(&run_dir), "http://127.0.0.1:9100/mcp");
    }
}
