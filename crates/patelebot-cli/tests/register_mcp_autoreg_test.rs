//! Hermetic coverage for daemon-start vendor MCP auto-registration in the
//! **pi-only** fork.
//!
//! Every home/config/bin variable is pinned under one temp directory. The
//! command must never inspect or modify the developer's real vendor configs.
//!
//! The contract this file pins: this fork drives pi only, and pi's tool face
//! arrives through the managed-session bridge — there is NO vendor config file
//! for patelebot to register into. So `internal register-mcp` (and the
//! daemon-start hook that shares `auto_register_vendor_mcp`) is an honest
//! no-op: empty results, exit 0, and pre-existing vendor config files — even
//! ones carrying legacy patelebot entries — are left byte-identical.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Sandbox {
    _tmp: TempDir,
    home: PathBuf,
    patelebot_home: PathBuf,
    xdg_home: PathBuf,
    empty_path: PathBuf,
    pi_bin: PathBuf,
}

/// The legacy vendor config files an EXISTING multi-vendor machine would
/// still carry: a sibling server plus patelebot's own old stdio entry. The
/// pi-only fork must leave every one of them untouched.
fn seed_legacy_entries(home: &Path, xdg_home: &Path) -> Vec<PathBuf> {
    let claude_json = home.join(".claude.json");
    let codex_toml = home.join(".codex/config.toml");
    let grok_toml = home.join(".grok/config.toml");
    let opencode_json = xdg_home.join("opencode/opencode.json");
    let kimi_json = home.join(".kimi-code/mcp.json");
    let agy_json = home.join(".gemini/config/mcp_config.json");

    std::fs::write(
        &claude_json,
        r#"{"userID":"keep-me","mcpServers":{"sibling":{"command":"sibling"},"patelebot":{"command":"/old/path/patelebot","args":["internal","mcp-serve"],"env":{}}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(codex_toml.parent().unwrap()).unwrap();
    std::fs::write(
        &codex_toml,
        "[mcp_servers.patelebot]\ncommand = \"/old/path/patelebot\"\nargs = [\"internal\", \"mcp-serve\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(grok_toml.parent().unwrap()).unwrap();
    std::fs::write(
        &grok_toml,
        "[mcp_servers.patelebot]\ncommand = \"/old/path/patelebot\"\nargs = [\"internal\", \"mcp-serve\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(opencode_json.parent().unwrap()).unwrap();
    std::fs::write(
        &opencode_json,
        r#"{"mcp":{"patelebot":{"type":"local","command":["/old/path/patelebot","internal","mcp-serve"]}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(kimi_json.parent().unwrap()).unwrap();
    std::fs::write(
        &kimi_json,
        r#"{"mcpServers":{"patelebot":{"url":"http://127.0.0.1:7331/mcp"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(agy_json.parent().unwrap()).unwrap();
    std::fs::write(
        &agy_json,
        r#"{"mcpServers":{"patelebot":{"serverUrl":"http://127.0.0.1:7331/mcp"}}}"#,
    )
    .unwrap();

    vec![
        claude_json,
        codex_toml,
        grok_toml,
        opencode_json,
        kimi_json,
        agy_json,
    ]
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("sandbox");
        let home = root.join("home");
        let patelebot_home = root.join("patelebot-home");
        let xdg_home = root.join("xdg-config");
        let empty_path = root.join("empty-path");
        for dir in [&home, &patelebot_home, &xdg_home, &empty_path] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let pi_bin = root.join("bins").join("pi");
        std::fs::create_dir_all(pi_bin.parent().unwrap()).unwrap();
        write_fake_bin(&pi_bin);

        Self {
            _tmp: tmp,
            home,
            patelebot_home,
            xdg_home,
            empty_path,
            pi_bin,
        }
    }

    fn run(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_patelebot"))
            .args(["internal", "register-mcp", "--json"])
            .env("HOME", &self.home)
            .env("PATELEBOT_HOME", &self.patelebot_home)
            .env("XDG_CONFIG_HOME", &self.xdg_home)
            .env("PATH", &self.empty_path)
            .env("PATELEBOT_PI_BIN", &self.pi_bin)
            .output()
            .expect("run internal register-mcp")
    }
}

fn write_fake_bin(path: &Path) {
    std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

fn parse_output(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "register-mcp failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON output")
}

fn snapshot(paths: &[PathBuf]) -> Vec<(PathBuf, String)> {
    paths
        .iter()
        .map(|p| (p.clone(), std::fs::read_to_string(p).unwrap()))
        .collect()
}

/// The pi-only contract: no vendor carries a native MCP config, so
/// registration is an empty, successful no-op that writes NOTHING — even on a
/// machine that still has legacy multi-vendor configs on disk.
#[test]
fn auto_registration_is_a_no_op_in_the_pi_only_fork() {
    let sb = Sandbox::new();
    let seeded = seed_legacy_entries(&sb.home, &sb.xdg_home);
    let before = snapshot(&seeded);

    let out = parse_output(&sb.run());
    let results = out["results"].as_array().unwrap();
    assert!(
        results.is_empty(),
        "pi-only fork registers no vendor config: {results:?}"
    );

    // Every legacy config is byte-identical afterwards: no patelebot entry
    // added, no sibling removed, no file rewritten.
    for (path, body) in snapshot(&seeded) {
        let prior = before.iter().find(|(p, _)| *p == path).unwrap();
        assert_eq!(prior.1, body, "{} must be untouched", path.display());
    }

    // An installed pi binary must not cause any ~/.pi config write either —
    // pi's tools arrive through the managed-session bridge, not a config file.
    assert!(
        !sb.home.join(".pi").exists(),
        "an installed Pi binary must not cause any ~/.pi config write"
    );
}

/// Idempotency: a repeat run (e.g. every daemon start) produces the same
/// empty result and still touches nothing.
#[test]
fn repeated_registration_runs_are_identical_no_ops() {
    let sb = Sandbox::new();
    let seeded = seed_legacy_entries(&sb.home, &sb.xdg_home);
    let before = snapshot(&seeded);

    let first = parse_output(&sb.run());
    let second = parse_output(&sb.run());
    assert_eq!(first, second, "registration must be idempotent");
    assert!(first["results"].as_array().unwrap().is_empty());

    for (path, body) in snapshot(&seeded) {
        let prior = before.iter().find(|(p, _)| *p == path).unwrap();
        assert_eq!(prior.1, body, "{} must be untouched", path.display());
    }
}
