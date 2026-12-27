//! Linux `/proc` coverage for the external-Pi-CLI single-writer guard: a real
//! spawned process named `pi-bolt` holding `--session <path>` is detected, a
//! patele-managed body (env `PATELE_CHAT_SID`) is not.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use patele_harness::execution::pi_cli_guard::external_pi_session_holder;
use patele_harness::execution::pi_sessions::encode_cwd;

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawn a real process whose `/proc/<pid>/cmdline` looks like a Pi CLI:
/// `pi-bolt -c ... --session <path>` (argv[0] set with `bash`'s `exec -a`).
/// `python3 -c` ignores the trailing args so the process just sleeps.
fn spawn_fake_pi_bolt(project: &Path, session_file: &Path, managed: bool) -> Child {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg("exec -a pi-bolt python3 -c 'import time; time.sleep(30)' --session \"$1\"")
        .arg("bash")
        .arg(session_file)
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if managed {
        cmd.env("PATELE_CHAT_SID", "s1");
    }
    cmd.spawn().unwrap()
}

fn session_fixture(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let bucket = root.join("sessions").join(encode_cwd(&project));
    std::fs::create_dir_all(&bucket).unwrap();
    let session_file = bucket.join("2026-01-01T00-00-00_patele-s1.jsonl");
    std::fs::write(
        &session_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"patele-s1\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    (project, session_file)
}

#[test]
fn spawned_pi_bolt_with_explicit_session_is_detected_and_managed_bodies_are_not() {
    let tmp = tempfile::tempdir().unwrap();
    let (project, session_file) = session_fixture(tmp.path());

    // 1. An external pi-bolt CLI holding `--session <path>`.
    let child = spawn_fake_pi_bolt(&project, &session_file, false);
    let child = KillOnDrop(child);
    let pid = child.0.id();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut holder = None;
    while Instant::now() < deadline {
        holder = external_pi_session_holder(&session_file, "patele-s1");
        if holder.as_ref().is_some_and(|h| h.pid == pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let holder = holder.expect("external pi-bolt process must be detected");
    assert_eq!(holder.pid, pid);
    assert_eq!(holder.reason, "--session <path>");
    assert!(holder.command.contains("--session"), "{}", holder.command);
    drop(child);

    // Give the kernel a moment to reap the killed child.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if external_pi_session_holder(&session_file, "patele-s1").is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        external_pi_session_holder(&session_file, "patele-s1").is_none(),
        "a gone process must not be reported"
    );

    // 2. The SAME invocation carrying `PATELE_CHAT_SID` is a patele-managed
    // body (patele spawned it) and must never count as an external holder.
    let managed = KillOnDrop(spawn_fake_pi_bolt(&project, &session_file, true));
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        external_pi_session_holder(&session_file, "patele-s1").is_none(),
        "patele-managed body (PATELE_CHAT_SID) must not be treated as external"
    );
    drop(managed);
}
