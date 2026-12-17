//! v0.8.x — doctor readiness-surface contract.
//!
//! This fork drives **pi only**, so the readiness report has exactly one agent
//! row. Everything else (daemon, version, pricing, home layout, project skill
//! migration advisory) is fork-level and unchanged.

use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;
use patelebot_core::config::ProjectEntry;
use tempfile::TempDir;

const LOCAL_HOST: &str = "local";

struct Sandbox {
    _tmp: TempDir,
    patelebot_home: PathBuf,
    fake_home: PathBuf,
    pi_bin: PathBuf,
}

fn write_fake_vendor_bin(dir: &Path, name: &str, output: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\necho '{output}'\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn write_failing_vendor_bin(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// Every environment variable doctor (and everything it probes) reads, pinned
/// to the sandbox — `HOME` so the home-layout / pricing checks land in the
/// sandbox, `PATELEBOT_HOME` for state, `NO_COLOR` so the output is stable.
fn sandbox() -> Sandbox {
    let tmp = TempDir::new().unwrap();
    let patelebot_home = tmp.path().join("patelebot-home");
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&patelebot_home).unwrap();
    std::fs::create_dir_all(&fake_home).unwrap();
    let pi_bin = write_fake_vendor_bin(tmp.path(), "fake-pi.sh", "0.83.0");
    Sandbox {
        _tmp: tmp,
        patelebot_home,
        fake_home,
        pi_bin,
    }
}

fn doctor_command(sb: &Sandbox) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_patelebot"));
    command
        .arg("doctor")
        .env("PATELEBOT_HOME", &sb.patelebot_home)
        .env("HOME", &sb.fake_home)
        .env("PATELEBOT_PI_BIN", &sb.pi_bin)
        .env("NO_COLOR", "1")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    command
}

fn run_bare_doctor(sb: &Sandbox) -> (String, i32) {
    let out = doctor_command(sb).output().expect("spawn patelebot doctor");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

fn agent_row<'a>(stdout: &'a str, vendor: &str) -> &'a str {
    let marker = format!("] {vendor}");
    stdout
        .lines()
        .find(|line| line.contains(&marker))
        .unwrap_or_else(|| panic!("missing {vendor} row in:\n{stdout}"))
}

#[test]
fn bare_doctor_renders_the_readiness_contract() {
    let sb = sandbox();
    let (stdout, _code) = run_bare_doctor(&sb);
    for expected in [
        "patelebot doctor — readiness checkup",
        "pi",
        "daemon",
        "version",
        "pricing",
        "home",
        "summary:",
    ] {
        assert!(
            stdout.contains(expected),
            "bare doctor output missing {expected:?}. stdout:\n{stdout}",
        );
    }
    // The fork drives pi only — no other vendor row may appear.
    for removed in ["claude", "codex", "grok", "opencode", "kimi", "dsh", "agy"] {
        let marker = format!("] {removed}");
        assert!(
            !stdout.contains(&marker),
            "doctor must not render a `{removed}` row (this fork drives pi only). stdout:\n{stdout}"
        );
    }
    let pi_notice = patelebot_core::host_registry::AgentProbeSpec::by_vendor("pi")
        .and_then(patelebot_core::host_registry::AgentProbeSpec::tool_surface_notice)
        .unwrap();
    assert!(
        stdout.contains(&pi_notice),
        "doctor must explain managed Pi versus plain shell Pi: {stdout}"
    );
    assert!(
        !stdout.contains("tmux"),
        "tmux is not a readiness dependency. stdout:\n{stdout}"
    );
}

/// Pi's tools arrive through the managed session bridge — there is no
/// per-vendor MCP config file, so the pi row must never report an MCP
/// registration state.
#[test]
fn pi_row_never_reports_mcp_registration_state() {
    let sb = sandbox();
    let (stdout, code) = run_bare_doctor(&sb);
    assert!(
        !stdout.contains("MCP not registered"),
        "pi has no MCP config file to register. stdout:\n{stdout}"
    );
    assert_eq!(code, 0);
}

#[test]
fn doctor_warns_for_legacy_project_skill_entity_without_failing() {
    let sb = sandbox();
    let project = sb._tmp.path().join("legacy-project");
    std::fs::create_dir_all(project.join(".claude/skills/old-skill")).unwrap();
    patelebot_core::config::upsert_project(
        &sb.patelebot_home,
        ProjectEntry {
            slug: "legacy-project".to_string(),
            path: project,
            host: LOCAL_HOST.to_string(),
            remote_slug: None,
            remote_path: None,
            team: "dev".to_string(),
            installed_at: Utc::now(),
        },
    )
    .unwrap();

    let (stdout, code) = run_bare_doctor(&sb);
    assert!(
        stdout.contains("projects\n  [WARN] skills")
            && stdout.contains("legacy-project")
            && stdout.contains("patelebot skill migrate-project"),
        "doctor must emit one migration advisory line. stdout:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("[WARN] skills").count(),
        1,
        "doctor must aggregate the advisory into one line. stdout:\n{stdout}"
    );
    assert_eq!(code, 0, "project-skill advisory must never fail doctor");
}

#[test]
fn bare_doctor_fails_when_pi_binary_is_not_resolvable() {
    let sb = sandbox();
    let out = doctor_command(&sb)
        .env("PATELEBOT_PI_BIN", sb._tmp.path().join("does-not-exist"))
        .output()
        .expect("spawn patelebot doctor");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains("[FAIL] pi"),
        "expected a FAIL pi row. stdout:\n{stdout}",
    );
    assert!(stdout.contains("NOT READY (fix the FAIL lines above)"));
    assert_eq!(
        out.status.code().unwrap_or(-1),
        1,
        "missing pi binary must exit 1. stdout:\n{stdout}",
    );
}

#[test]
fn bare_doctor_fails_when_pi_version_probe_exits_nonzero() {
    let sb = sandbox();
    let broken_pi = write_failing_vendor_bin(sb._tmp.path(), "broken-pi.sh");
    let output = doctor_command(&sb)
        .env("PATELEBOT_PI_BIN", broken_pi)
        .output()
        .expect("doctor with broken pi binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1));
    let row = agent_row(&stdout, "pi");
    assert!(row.contains("[FAIL]"));
    assert!(row.contains("--version` failed (exit 1)"));
}

#[test]
fn bare_doctor_exits_zero_when_pi_is_ready() {
    let sb = sandbox();
    let (stdout, code) = run_bare_doctor(&sb);
    let row = agent_row(&stdout, "pi");
    assert!(
        row.contains("[PASS]"),
        "expected a PASS pi row. stdout:\n{stdout}"
    );
    assert_eq!(code, 0, "no critical check should FAIL. stdout:\n{stdout}");
    assert!(
        stdout.contains("READY"),
        "summary should say READY. stdout:\n{stdout}",
    );
}

#[test]
fn daemon_down_start_hint_is_the_last_non_empty_line() {
    let sb = sandbox();
    let (stdout, _) = run_bare_doctor(&sb);
    assert_eq!(
        stdout.lines().rfind(|line| !line.is_empty()),
        Some("daemon not running — start it:  patelebot daemon start")
    );
}

#[test]
fn doctor_help_hides_migration_flags_but_keeps_verify_mcp_visible() {
    let bin = env!("CARGO_BIN_EXE_patelebot");
    let out = Command::new(bin)
        .args(["doctor", "--help"])
        .output()
        .expect("spawn patelebot doctor --help");
    assert!(
        out.status.success(),
        "patelebot doctor --help should exit 0"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);

    // Historical one-shot migration / repair flags were removed outright
    // (pre-v1.0 = no back-compat shims), so `--help` must not advertise
    // any of them.
    for hidden in [
        "--tool-surface",
        "--install-memory-bridge",
        "--reset-shipped-teams",
        "--validate-team",
        "--migrate-recommended-agents",
        "--screenshot-smoke",
        "--migrate-v041-to-v042",
        "--migrate-workflow-to-patelebot-dir",
        "--gc-claude-jobs",
        "--update-hooks",
        "--check-pricing-version",
        "--check-codex-version",
        "--check-codex-auth",
        "--check-codex-auto-critic",
        "--check-cost-orphan",
        "--install-hooks",
        "--migrate-hook-commands",
    ] {
        assert!(
            !stdout.contains(hidden),
            "patelebot doctor --help should hide {hidden:?} now; got:\n{stdout}",
        );
    }

    // `--verify-mcp` (+ its `--json` pair) is the one flag called out by
    // name as needing to keep working — it must stay visible.
    assert!(
        stdout.contains("--verify-mcp"),
        "patelebot doctor --help must keep advertising --verify-mcp; got:\n{stdout}",
    );
    assert!(
        stdout.contains("--json"),
        "patelebot doctor --help must keep advertising --json; got:\n{stdout}",
    );
    assert!(
        stdout.contains("--repair-progress"),
        "patelebot doctor --help must advertise progress repair; got:\n{stdout}",
    );
}
