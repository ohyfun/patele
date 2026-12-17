//! `pi_bin()` resolution — the single seam that decides where the daemon
//! looks for the Pi CLI. Lives in an integration binary because it mutates
//! process-wide `HOME`/`PATH`/`PATELEBOT_PI_BIN` (AGENTS.md §五).

use std::ffi::OsString;

use patelebot_harness::pi_bin;
use serial_test::serial;

const ENV_KEYS: &[&str] = &["HOME", "PATH", "PATELEBOT_PI_BIN"];

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn capture() -> Self {
        Self {
            saved: ENV_KEYS
                .iter()
                .copied()
                .map(|key| (key, std::env::var_os(key)))
                .collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.iter().rev() {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

/// Write a fake executable `pi` at `dir/pi` (0755 on Unix).
fn write_executable_pi(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let pi = dir.join("pi");
    std::fs::write(&pi, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    pi
}

/// A detached daemon's PATH often omits `~/.local/bin`; `pi_bin` must still
/// find the user's install there rather than returning a bare `pi` that dies
/// with ENOENT.
#[test]
#[serial]
fn falls_back_to_local_bin_when_not_on_path() {
    let _guard = EnvGuard::capture();
    let home = tempfile::tempdir().unwrap();
    let pi = write_executable_pi(&home.path().join(".local/bin"));
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::remove_var("PATELEBOT_PI_BIN");
        std::env::set_var("PATH", "/usr/bin:/bin"); // no `pi` here
    }
    assert_eq!(pi_bin(), pi.to_string_lossy());
}

/// PATH precedence wins: when `pi` is on PATH, `pi_bin` keeps the bare name so
/// the spawn resolves through the user's own PATH ordering.
#[test]
#[serial]
fn prefers_the_bare_name_when_on_path() {
    let _guard = EnvGuard::capture();
    let home = tempfile::tempdir().unwrap();
    let on_path = home.path().join("onthepath");
    let _pi = write_executable_pi(&on_path);
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::remove_var("PATELEBOT_PI_BIN");
        std::env::set_var("PATH", &on_path);
    }
    assert_eq!(pi_bin(), "pi");
}

/// An explicit `PATELEBOT_PI_BIN` is authoritative over both PATH and the
/// `~/.local/bin` fallback.
#[test]
#[serial]
fn env_override_wins() {
    let _guard = EnvGuard::capture();
    let home = tempfile::tempdir().unwrap();
    let explicit = write_executable_pi(&home.path().join("explicit"));
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("PATELEBOT_PI_BIN", &explicit);
        std::env::set_var("PATH", "/usr/bin:/bin");
    }
    assert_eq!(pi_bin(), explicit.to_string_lossy());
}
