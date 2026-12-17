//! Pure Pi RPC child argv/env construction.

use std::path::{Path, PathBuf};

use crate::execution::mcp_config::{project_bridge_child_env, SessionMcpEndpoint};
use crate::{PermissionMode, SpawnCtx};

pub const PI_BIN_ENV: &str = "PATELEBOT_PI_BIN";

#[derive(Debug, Clone)]
pub enum PiSessionArg {
    Fresh { session_id: String },
    Resume { session_file: PathBuf },
}

#[derive(Debug, Clone)]
pub struct PiSpawnInput {
    pub session: PiSessionArg,
    pub bridge_extension: PathBuf,
    /// The patelebot MCP endpoint this session's bridge extension dials.
    /// **Required, not optional**: `ToolSurfaceMode::ManagedSessionBridge`
    /// means the bridge IS the tool surface, and the extension hard-fails on
    /// load without it — so a Pi spawn spec cannot be built without one, and
    /// the caller resolves it (or refuses the spawn) up front.
    pub mcp: SessionMcpEndpoint,
    pub system_prompt: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PiSpawnSpec {
    pub bin: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

pub fn pi_bin() -> String {
    if let Ok(path) = std::env::var(PI_BIN_ENV) {
        let path = path.trim();
        if !path.is_empty() {
            return path.to_string();
        }
    }
    // Prefer the bare name — it resolves on PATH at spawn time, so a user's
    // own PATH ordering wins. A detached daemon, however, is frequently
    // started from a non-interactive shell whose PATH omits `~/.local/bin`
    // (a standard XDG user install dir), so `pi` lives there yet a bare `pi`
    // dies with ENOENT. Fall back to that absolute path only when `pi` is NOT
    // on PATH at all; the bare name stays otherwise so a real failure stays
    // honest (and [`spawn_error_message`] names both remedies).
    if is_on_path("pi") {
        return "pi".to_string();
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = Path::new(&home).join(".local/bin/pi");
        if executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "pi".to_string()
}

/// True when `name` is an executable file on any `PATH` entry.
fn is_on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| executable_file(&dir.join(name)))
    })
}

/// True when `path` is a regular file with at least one executable bit.
fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Map a `pi` child spawn failure to an actionable message. A `NotFound`
/// (ENOENT) is the single most common operator mistake — the Pi CLI is not on
/// the daemon's PATH (or `PATELEBOT_PI_BIN` is unset) — so name both remedies
/// instead of leaking a bare "No such file or directory", which reads like a
/// transient file error rather than a configuration gap. Any other io error
/// keeps its original text.
pub fn spawn_error_message(bin: &str, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!(
            "找不到 Pi 可执行文件 `{bin}` (No such file or directory) —— 请把 pi 加入 daemon 的 PATH,或设置 {PI_BIN_ENV} 指向它的完整路径;`patelebot doctor` 会给出当前状态"
        )
    } else {
        format!("spawn {bin}: {error}")
    }
}

pub fn build_spawn_spec(ctx: &SpawnCtx, input: PiSpawnInput) -> PiSpawnSpec {
    let mut args = vec!["--mode".to_string(), "rpc".to_string()];
    match input.session {
        PiSessionArg::Fresh { session_id } => {
            args.push("--session-id".to_string());
            args.push(session_id);
        }
        PiSessionArg::Resume { session_file } => {
            args.push("--session".to_string());
            args.push(session_file.to_string_lossy().into_owned());
        }
    }
    if ctx.permission_mode == PermissionMode::Hitl {
        // Pi keeps explicitly supplied CLI extensions under this flag. In
        // strict HITL mode that leaves the patelebot bridge loaded while keeping
        // later user extensions from rewriting an already-approved tool call.
        args.push("--no-extensions".to_string());
    }
    args.push("-e".to_string());
    args.push(input.bridge_extension.to_string_lossy().into_owned());
    // Catalog registration is patelebot's project-trust decision. Managed Pi
    // sessions therefore bypass Pi's separate interactive trust prompt.
    args.push("--approve".to_string());
    if let Some(path) = input.system_prompt {
        args.push("--system-prompt".to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    if let Some(model) = input.model.filter(|value| !value.trim().is_empty()) {
        args.push("--model".to_string());
        args.push(model);
    }
    if let Some(effort) = input.effort.filter(|value| !value.trim().is_empty()) {
        args.push("--thinking".to_string());
        args.push(effort);
    }

    PiSpawnSpec {
        bin: pi_bin(),
        args,
        env: child_env(ctx, &input.mcp),
        cwd: ctx.cwd.clone(),
    }
}

/// Pi's dialect of the session MCP endpoint is child env — the same projection
/// every other vendor gets as a config file or an RPC parameter. It is built
/// from the resolved endpoint, never read off the parent process: `patelebot
/// start` exports nothing, so an inherited-env bridge dies on load even on a
/// perfectly healthy default daemon.
fn child_env(ctx: &SpawnCtx, mcp: &SessionMcpEndpoint) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATELEBOT_CHAT_SID".to_string(), ctx.sid.clone()),
        (
            "PATELEBOT_PERMISSION_MODE".to_string(),
            match ctx.permission_mode {
                PermissionMode::Skip => "skip",
                PermissionMode::Hitl => "hitl",
            }
            .to_string(),
        ),
    ];
    env.extend(project_bridge_child_env(mcp));
    env
}

pub fn deterministic_session_id(sid: &str) -> String {
    format!("patelebot-{sid}")
}

pub fn is_absolute_prompt(path: &Path) -> bool {
    path.is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::mcp_config::{BRIDGE_MCP_BEARER_ENV, BRIDGE_MCP_URL_ENV};

    fn ctx(mode: PermissionMode) -> SpawnCtx {
        SpawnCtx {
            generation: 0,
            slug: "demo".to_string(),
            sid: "s42".to_string(),
            owner: "user:web-api".into(),
            cwd: PathBuf::from("/tmp/demo"),
            project_dir: PathBuf::from("/tmp/demo"),
            secret: "sekret".to_string(),
            permission_mode: mode,
            ..SpawnCtx::default()
        }
    }

    fn spec(mode: PermissionMode) -> PiSpawnSpec {
        build_spawn_spec(
            &ctx(mode),
            PiSpawnInput {
                session: PiSessionArg::Fresh {
                    session_id: deterministic_session_id("s42"),
                },
                bridge_extension: PathBuf::from("/tmp/bridge.mjs"),
                mcp: SessionMcpEndpoint::at("http://127.0.0.1:9100/mcp", "s42", "sekret").unwrap(),
                system_prompt: None,
                model: None,
                effort: None,
            },
        )
    }

    fn env_of(spec: &PiSpawnSpec, key: &str) -> Option<String> {
        spec.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    /// The regression this whole seam exists for: the bridge extension
    /// hard-fails on load without an endpoint, and `patelebot start` exports
    /// nothing — so an endpoint inherited from the parent process meant every
    /// `/new pi` died on a perfectly healthy default daemon. The endpoint is
    /// now an input, so a Pi spawn spec cannot exist without one.
    #[test]
    fn child_env_always_carries_the_resolved_endpoint() {
        for mode in [PermissionMode::Skip, PermissionMode::Hitl] {
            let spec = spec(mode);
            assert_eq!(
                env_of(&spec, BRIDGE_MCP_URL_ENV).as_deref(),
                Some("http://127.0.0.1:9100/mcp"),
                "bridge url must come from the endpoint, never the parent env"
            );
            assert_eq!(
                env_of(&spec, BRIDGE_MCP_BEARER_ENV).as_deref(),
                Some("patelebot-sid:s42:sekret")
            );
            assert_eq!(env_of(&spec, "PATELEBOT_CHAT_SID").as_deref(), Some("s42"));
        }
    }

    #[test]
    fn permission_mode_is_projected_and_hitl_pins_extensions() {
        assert_eq!(
            env_of(&spec(PermissionMode::Skip), "PATELEBOT_PERMISSION_MODE").as_deref(),
            Some("skip")
        );
        let hitl = spec(PermissionMode::Hitl);
        assert_eq!(
            env_of(&hitl, "PATELEBOT_PERMISSION_MODE").as_deref(),
            Some("hitl")
        );
        assert!(hitl.args.iter().any(|a| a == "--no-extensions"));
        assert!(!spec(PermissionMode::Skip)
            .args
            .iter()
            .any(|a| a == "--no-extensions"));
    }

    /// The bearer is the session principal; it must never reach argv (process
    /// listings are world-readable).
    #[test]
    fn the_principal_never_lands_in_argv() {
        let spec = spec(PermissionMode::Skip);
        assert!(spec.args.iter().all(|a| !a.contains("sekret")));
        assert!(spec.args.iter().any(|a| a == "-e"));
    }

    /// A missing `pi` binary must surface as an ACTIONABLE message naming both
    /// remedies — not a bare "No such file or directory", which reads like a
    /// transient file error and hides the real fix.
    #[test]
    fn missing_binary_error_names_the_remedy() {
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        let msg = spawn_error_message("pi", not_found);
        assert!(
            msg.contains(PI_BIN_ENV),
            "the ENOENT message must name {PI_BIN_ENV}: {msg}"
        );
        assert!(
            msg.contains("PATH"),
            "the ENOENT message must mention PATH: {msg}"
        );
        assert!(
            msg.contains("doctor"),
            "the ENOENT message must point at `patelebot doctor`: {msg}"
        );

        // Any other io error keeps the original text, prefixed with the bin.
        let other = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "boom");
        let msg = spawn_error_message("pi", other);
        assert!(msg.starts_with("spawn pi:"), "{msg}");
        assert!(msg.contains("boom"), "{msg}");
    }
}
