//! Single-writer guard between patele's managed body and an EXTERNAL
//! `pi` / `pi-bolt` CLI process working on the same session transcript.
//!
//! A Pi transcript is an append-only session file with a tree (each entry
//! points at its `parentId`). Neither `pi` nor `pi-bolt` takes a file lock on
//! it: two processes that open the same session both keep their own in-memory
//! leaf and append entries pointing at it — the file forks into concurrent
//! branches and whichever wrote last owns the active context. That is exactly
//! the multi-endpoint failure this guard prevents: before patele resumes,
//! rebuilds, submits a turn to, or deletes a session, it asks whether an
//! external Pi CLI process currently holds that session's transcript.
//!
//! ## How an external holder is recognised (Linux `/proc`)
//!
//! patele-managed bodies always carry `PATELE_CHAT_SID` in their child env
//! (`spawn_spec::child_env`) and are never "external". For every other live
//! process that looks like a Pi CLI (`pi` / `pi-bolt` / the node entrypoint):
//!
//! - `--session <path>` — exact transcript file (canonicalized).
//! - `--session <id>` / `--session-id <id>` — session id match (full or
//!   prefix, the way Pi resolves it).
//! - `-c` / `--continue` — resumes the newest session of the process's cwd
//!   bucket (`encode_cwd(cwd)`): holds this transcript when it is the newest
//!   `.jsonl` in its bucket, or when the process wrote it after starting.
//! - `-r` / `--resume` — the picker opens the newest session of its cwd bucket
//!   by default (same newest check); if the user picked an older session and
//!   has written to it, its mtime is at/after the process start (written-by-
//!   this-process check).
//! - `--no-session` (ephemeral) never touches a transcript and is ignored.
//!
//! Honest scope: a plain interactive `pi` / `pi-bolt` TUI process started with
//! NO session flags keeps its argv bare even after `/resume`, and neither pi
//! nor pi-bolt holds a lock or an open fd on the transcript between writes —
//! there is nothing to observe, so such a process is NOT detected (the guard
//! must not claim every session written after any long-lived TUI started,
//! which would block unrelated web work). Explicit `--session` / `--session-id`
//! / `-c` / `-r` invocations and patele-managed bodies are covered. The guard
//! is a strong best-effort single-writer protection matching patele's same-uid
//! soft-identity model, not a kernel lock.

use std::path::{Path, PathBuf};

/// An external Pi CLI process currently holding a session transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSessionHolder {
    /// OS pid of the external process.
    pub pid: u32,
    /// The process command line, space-joined (truncated) for the message.
    pub command: String,
    /// Which rule matched (stable token, also useful in tests/logs).
    pub reason: &'static str,
}

impl std::fmt::Display for ExternalSessionHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} ({}) [{}]", self.pid, self.command, self.reason)
    }
}

/// Facts about one candidate process, decoupled from `/proc` so the matching
/// rules are pure and unit-testable.
pub struct ProcessFacts<'a> {
    pub argv: &'a [String],
    /// The process working directory (`/proc/<pid>/cwd`), when readable.
    pub cwd: Option<&'a Path>,
    /// Process start time in Unix epoch milliseconds, when known.
    pub started_at_ms: Option<i64>,
    /// `true` when the process env carries `PATELE_CHAT_SID` — a body patele
    /// itself spawned (never "external").
    pub patele_managed: bool,
}

/// Whether `argv` is a Pi/Pi-Bolt CLI invocation (binary name or Node/Bun
/// entrypoint). Kept narrow so an unrelated process never blocks a session.
fn is_pi_cli(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let base = Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if matches!(base, "pi" | "pi-bolt") {
        return true;
    }
    if matches!(base, "node" | "nodejs" | "bun") {
        return argv.iter().skip(1).take(2).any(|arg| {
            let name = Path::new(arg)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            matches!(name, "pi" | "pi-bolt")
                || arg.contains("/pi-coding-agent/")
                || arg.contains("/.pi-bolt/")
        });
    }
    argv.first()
        .is_some_and(|first| first.contains("/pi-coding-agent/") || first.contains("/.pi-bolt/"))
}

/// Session-targeting flags extracted from argv.
#[derive(Debug, Default, PartialEq, Eq)]
struct SessionArgs {
    session_target: Option<String>,
    session_id: Option<String>,
    session_dir: Option<String>,
    continue_newest: bool,
    resume_newest: bool,
    no_session: bool,
}

fn parse_session_args(argv: &[String]) -> SessionArgs {
    let mut out = SessionArgs::default();
    // Skip argv[0]; for a Node/Bun CLI the script path is argv[1] and carries
    // no flags, so scanning it harmlessly finds nothing.
    let mut i = 1usize;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            break;
        }
        let mut take_value = |name: &str, inline: Option<&str>| -> Option<String> {
            if let Some(value) = inline {
                return Some(value.to_string());
            }
            i += 1;
            argv.get(i).cloned().filter(|_| !name.is_empty())
        };
        if arg == "--session" {
            if let Some(value) = take_value("--session", None) {
                out.session_target = Some(value);
            }
        } else if let Some(value) = arg.strip_prefix("--session=") {
            out.session_target = Some(value.to_string());
        } else if arg == "--session-id" {
            if let Some(value) = take_value("--session-id", None) {
                out.session_id = Some(value);
            }
        } else if let Some(value) = arg.strip_prefix("--session-id=") {
            out.session_id = Some(value.to_string());
        } else if arg == "--session-dir" {
            if let Some(value) = take_value("--session-dir", None) {
                out.session_dir = Some(value);
            }
        } else if let Some(value) = arg.strip_prefix("--session-dir=") {
            out.session_dir = Some(value.to_string());
        } else if arg == "--no-session" {
            out.no_session = true;
        } else if arg == "-c" || arg == "--continue" {
            out.continue_newest = true;
        } else if arg == "-r" || arg == "--resume" {
            out.resume_newest = true;
        }
        i += 1;
    }
    out
}

/// A path-looking `--session` value: contains a separator or ends in `.jsonl`.
fn looks_like_session_path(value: &str) -> bool {
    value.ends_with(".jsonl") || value.contains('/') || value.contains('\\')
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm_a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let norm_b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    norm_a == norm_b
}

/// The Pi cwd-bucket directory name for `cwd` (`--/path/to/dir--` shape is
/// produced by [`super::pi_sessions::encode_cwd`]).
fn cwd_matches_bucket(cwd: &Path, session_file: &Path) -> bool {
    let Some(bucket) = session_file.parent().and_then(|p| p.file_name()) else {
        return false;
    };
    let bucket = bucket.to_string_lossy();
    let normalized: PathBuf = cwd.components().collect();
    if super::pi_sessions::encode_cwd(&normalized) == bucket {
        return true;
    }
    cwd.canonicalize()
        .map(|canonical| super::pi_sessions::encode_cwd(&canonical) == bucket)
        .unwrap_or(false)
}

/// Pure ownership decision for one process.
///
/// `session_file` is the transcript, `session_id` its Pi session id (header
/// id, e.g. `patele-s3` or a foreign uuid), `session_mtime_ms` the file's last
/// write time in epoch milliseconds (for the recent-write rule) and
/// `session_is_newest` whether it is the newest `.jsonl` in its bucket.
pub fn process_holds_session(
    facts: &ProcessFacts<'_>,
    session_file: &Path,
    session_id: &str,
    session_mtime_ms: Option<i64>,
    session_is_newest: bool,
) -> Option<&'static str> {
    if facts.patele_managed || !is_pi_cli(facts.argv) {
        return None;
    }
    let args = parse_session_args(facts.argv);
    if args.no_session {
        return None;
    }
    // `--session-dir` only redirects new sessions; an explicit target is what
    // matters. If the process points at a different session dir and names no
    // target, it cannot be writing this file through its cwd bucket.
    let session_dir_matches = match args.session_dir.as_deref() {
        None => true,
        Some(dir) => {
            let dir = Path::new(dir);
            session_file
                .parent()
                .and_then(|p| p.parent())
                .is_some_and(|root| same_file(root, dir))
                || dir
                    .file_name()
                    .zip(session_file.parent().and_then(|p| p.parent()))
                    .is_some_and(|(a, b)| a == b.file_name().unwrap_or_default())
        }
    };

    if let Some(target) = args.session_target.as_deref() {
        if looks_like_session_path(target) {
            if same_file(Path::new(target), session_file) {
                return Some("--session <path>");
            }
        } else if !session_id.is_empty()
            && (session_id == target
                || session_file
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem == target || stem.ends_with(&format!("_{target}"))))
        {
            return Some("--session <id>");
        }
    }
    if let Some(id) = args.session_id.as_deref() {
        // EXACT match only: a prefix test made `--session-id patele-s1` claim
        // `patele-s10`…`patele-s19` (sids are monotonic `s<N>`), blocking
        // unrelated sessions with a false 409.
        if !session_id.is_empty() && session_id == id {
            return Some("--session-id");
        }
    }
    // A `--session-dir` pointing at another root means this process cannot be
    // writing this transcript through its cwd bucket.
    if !session_dir_matches && args.session_target.is_none() {
        return None;
    }
    let bucket = facts
        .cwd
        .is_some_and(|cwd| cwd_matches_bucket(cwd, session_file));
    if !bucket {
        return None;
    }
    // `-c` / `-r` select a session from their cwd bucket. Newest is the
    // default target; a transcript whose last write is at/after the process
    // start was written by that process after it selected the session (covers
    // a `-r` picker that chose an older session). A plain interactive TUI
    // (no flags) is deliberately NOT matched: it would claim every session
    // written after it started.
    // No forward fudge: a file written even slightly before the CLI started
    // belongs to the previous writer, not this process (the old `+1s` window
    // made a just-finished web turn look held by a freshly opened `pi -r`).
    let wrote_after_start = match (session_mtime_ms, facts.started_at_ms) {
        (Some(mtime), Some(started)) => mtime >= started,
        _ => false,
    };
    if args.continue_newest && (session_is_newest || wrote_after_start) {
        return Some("--continue (session selected in its workspace)");
    }
    if args.resume_newest && (session_is_newest || wrote_after_start) {
        return Some("--resume (session selected in its workspace)");
    }
    None
}

/// Find an EXTERNAL Pi CLI process currently holding `session_file`.
///
/// Linux reads `/proc`; other platforms return `None` (honest best-effort:
/// patele's guard simply cannot see processes there). Patele-managed bodies
/// (env `PATELE_CHAT_SID`) and this process itself are excluded.
pub fn external_pi_session_holder(
    session_file: &Path,
    session_id: &str,
) -> Option<ExternalSessionHolder> {
    #[cfg(target_os = "linux")]
    {
        linux::external_pi_session_holder(session_file, session_id)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (session_file, session_id);
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn read_cmdline(pid: u32) -> Option<Vec<String>> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        if raw.is_empty() {
            return None;
        }
        let args: Vec<String> = raw
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        (!args.is_empty()).then_some(args)
    }

    /// patele spawns its managed pi bodies with `PATELE_CHAT_SID` in the env
    /// (`pi_rpc` child env). `/proc/<pid>/environ` is NUL-separated.
    fn is_patele_managed(pid: u32) -> bool {
        std::fs::read(format!("/proc/{pid}/environ"))
            .map(|raw| {
                raw.split(|byte| *byte == 0)
                    .any(|entry| entry.starts_with(b"PATELE_CHAT_SID="))
            })
            .unwrap_or(false)
    }

    fn process_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    /// Process start time in Unix epoch milliseconds: `/proc/stat` `btime`
    /// (boot time seconds) + `/proc/<pid>/stat` field 22 (`starttime` in clock
    /// ticks). Field 2 (`comm`) can contain spaces/parens, so parse after the
    /// last `)`.
    fn process_start_ms(pid: u32, boot_time_secs: i64, clk_tck: i64) -> Option<i64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        // After comm, field 3 (state) is token 0; starttime (field 22) is
        // token 19.
        let start_ticks: i64 = rest.split_whitespace().nth(19)?.parse().ok()?;
        let secs = start_ticks as f64 / clk_tck as f64;
        Some(((boot_time_secs as f64 + secs) * 1000.0) as i64)
    }

    fn boot_time_secs() -> i64 {
        std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|raw| {
                raw.lines()
                    .find_map(|line| line.strip_prefix("btime "))
                    .and_then(|value| value.trim().parse::<i64>().ok())
            })
            .unwrap_or(0)
    }

    fn clk_tck() -> i64 {
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks > 0 {
            ticks as i64
        } else {
            100
        }
    }

    fn session_mtime_ms(session_file: &Path) -> Option<i64> {
        let modified = std::fs::metadata(session_file).ok()?.modified().ok()?;
        let duration = modified.duration_since(UNIX_EPOCH).ok()?;
        Some(duration.as_millis() as i64)
    }

    fn session_is_newest(session_file: &Path) -> bool {
        let Some(dir) = session_file.parent() else {
            return false;
        };
        let target =
            std::fs::canonicalize(session_file).unwrap_or_else(|_| session_file.to_path_buf());
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            let canonical = std::fs::canonicalize(&path).unwrap_or(path.clone());
            if newest.as_ref().is_none_or(|(stamp, _)| modified > *stamp) {
                newest = Some((modified, canonical));
            }
        }
        newest.is_some_and(|(_, path)| path == target)
    }

    pub(super) fn external_pi_session_holder(
        session_file: &Path,
        session_id: &str,
    ) -> Option<ExternalSessionHolder> {
        if !session_file.is_file() {
            return None;
        }
        let mtime_ms = session_mtime_ms(session_file);
        let newest = session_is_newest(session_file);
        let self_pid = std::process::id();
        let boot = boot_time_secs();
        let ticks = clk_tck();

        let mut best: Option<(u8, ExternalSessionHolder)> = None;
        let entries = std::fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == self_pid {
                continue;
            }
            let Some(argv) = read_cmdline(pid) else {
                continue;
            };
            if !is_pi_cli(&argv) {
                continue;
            }
            if is_patele_managed(pid) {
                continue;
            }
            let cwd = process_cwd(pid);
            let started_at_ms = process_start_ms(pid, boot, ticks);
            let facts = ProcessFacts {
                argv: &argv,
                cwd: cwd.as_deref(),
                started_at_ms,
                patele_managed: false,
            };
            let Some(reason) =
                process_holds_session(&facts, session_file, session_id, mtime_ms, newest)
            else {
                continue;
            };
            // Prefer explicit target matches over heuristic ones when several
            // Pi CLI processes are alive.
            let rank = match reason {
                "--session <path>" => 0,
                "--session <id>" => 1,
                "--session-id" => 2,
                "--continue (session selected in its workspace)" => 3,
                "--resume (session selected in its workspace)" => 4,
                _ => 5,
            };
            let command = argv.join(" ");
            let command = if command.chars().count() > 160 {
                format!("{}…", command.chars().take(159).collect::<String>())
            } else {
                command
            };
            let holder = ExternalSessionHolder {
                pid,
                command,
                reason,
            };
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((rank, holder));
            }
            if rank == 0 {
                break;
            }
        }
        best.map(|(_, holder)| holder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn facts<'a>(
        argv: &'a [String],
        cwd: Option<&'a Path>,
        started_at_ms: Option<i64>,
        patele_managed: bool,
    ) -> ProcessFacts<'a> {
        ProcessFacts {
            argv,
            cwd,
            started_at_ms,
            patele_managed,
        }
    }

    fn bucket_file(dir: &Path, cwd: &Path, name: &str) -> PathBuf {
        let bucket = dir.join(super::super::pi_sessions::encode_cwd(cwd));
        std::fs::create_dir_all(&bucket).unwrap();
        let path = bucket.join(name);
        std::fs::write(&path, "{}\n").unwrap();
        path
    }

    #[test]
    fn explicit_session_path_and_id_forms_match() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");

        let path_arg = argv(&["pi-bolt", "--session", file.to_str().unwrap()]);
        assert_eq!(
            process_holds_session(
                &facts(&path_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            Some("--session <path>")
        );
        let eq_arg = argv(&["pi-bolt", &format!("--session={}", file.display())]);
        assert_eq!(
            process_holds_session(
                &facts(&eq_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            Some("--session <path>")
        );
        let id_arg = argv(&["pi", "--session", "patele-s1"]);
        assert_eq!(
            process_holds_session(
                &facts(&id_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            Some("--session <id>")
        );
        // A bare prefix must NOT claim: `patele-s1` is another session's id
        // (monotonic `s<N>`: `patele-s1` vs `patele-s10`).
        let prefix_arg = argv(&["pi", "--session", "patele-s"]);
        assert_eq!(
            process_holds_session(
                &facts(&prefix_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
        let other_id = argv(&["pi-bolt", "--session-id", "patele-s10"]);
        assert_eq!(
            process_holds_session(
                &facts(&other_id, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
        // A `--session-dir` naming another root cannot hold this transcript.
        let dir_arg = argv(&["pi-bolt", "--session-dir", "/definitely/other", "-c"]);
        assert_eq!(
            process_holds_session(
                &facts(&dir_arg, Some(&project), Some(1000), false),
                &file,
                "patele-s1",
                Some(500),
                true,
            ),
            None
        );
        let sid_arg = argv(&["pi-bolt", "--session-id", "patele-s1"]);
        assert_eq!(
            process_holds_session(
                &facts(&sid_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            Some("--session-id")
        );
        // A different path does not match.
        let other = bucket_file(tmp.path(), &project, "2026-01-01_patele-s2.jsonl");
        let other_arg = argv(&["pi-bolt", "--session", other.to_str().unwrap()]);
        assert_eq!(
            process_holds_session(
                &facts(&other_arg, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn continue_and_resume_hold_the_newest_session_of_their_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");

        for (flag, reason) in [
            ("-c", "--continue (session selected in its workspace)"),
            ("--resume", "--resume (session selected in its workspace)"),
        ] {
            let args = argv(&["pi-bolt", flag]);
            assert_eq!(
                process_holds_session(
                    &facts(&args, Some(&project), Some(1000), false),
                    &file,
                    "patele-s1",
                    Some(500),
                    true,
                ),
                Some(reason)
            );
            // Not the newest and started long after the last write → not held.
            assert_eq!(
                process_holds_session(
                    &facts(&args, Some(&project), Some(10_000), false),
                    &file,
                    "patele-s1",
                    Some(500),
                    false,
                ),
                None
            );
            // Different cwd bucket → not held.
            let other_project = tmp.path().join("other");
            std::fs::create_dir_all(&other_project).unwrap();
            assert_eq!(
                process_holds_session(
                    &facts(&args, Some(&other_project), Some(1000), false),
                    &file,
                    "patele-s1",
                    Some(500),
                    true,
                ),
                None
            );
        }
    }

    #[test]
    fn resume_picker_that_selected_an_older_session_is_detected_by_write_time() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");
        let resume = argv(&["pi-bolt", "--resume"]);
        // The picker chose an older (non-newest) session and wrote it after
        // starting → held.
        assert_eq!(
            process_holds_session(
                &facts(&resume, Some(&project), Some(1_000_000), false),
                &file,
                "patele-s1",
                Some(1_005_000),
                false,
            ),
            Some("--resume (session selected in its workspace)")
        );
        // A session last written long before this `--resume` process started
        // and not the newest one → not held.
        assert_eq!(
            process_holds_session(
                &facts(&resume, Some(&project), Some(2_000_000), false),
                &file,
                "patele-s1",
                Some(1_000_000),
                false,
            ),
            None
        );
        // A `--resume` process in a different workspace is never matched.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(
            process_holds_session(
                &facts(&resume, Some(&elsewhere), Some(1_000_000), false),
                &file,
                "patele-s1",
                Some(1_005_000),
                false,
            ),
            None
        );
    }

    #[test]
    fn plain_interactive_tui_never_claims_sessions_it_has_no_flags_for() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");
        // A long-lived interactive `pi` / `pi-bolt` in the workspace (no
        // session flags) must not block sessions written by the web later —
        // there is no observable link between the bare TUI argv and a file.
        for spelling in [vec!["pi"], vec!["pi-bolt"]] {
            let args = argv(&spelling);
            assert_eq!(
                process_holds_session(
                    &facts(&args, Some(&project), Some(1_000_000), false),
                    &file,
                    "patele-s1",
                    Some(9_000_000),
                    true,
                ),
                None
            );
        }
    }

    #[test]
    fn managed_bodies_ephemeral_runs_and_other_programs_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");
        let explicit = argv(&["pi-bolt", "--session", file.to_str().unwrap()]);

        // patele's own spawned body (PATELE_CHAT_SID in env).
        assert_eq!(
            process_holds_session(
                &facts(&explicit, None, None, true),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
        // Ephemeral run never writes a session file.
        let ephemeral = argv(&[
            "pi-bolt",
            "--no-session",
            "--session",
            file.to_str().unwrap(),
        ]);
        assert_eq!(
            process_holds_session(
                &facts(&ephemeral, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
        // Unrelated binary that happens to carry the same arguments.
        let other = argv(&["python3", "--session", file.to_str().unwrap()]);
        assert_eq!(
            process_holds_session(
                &facts(&other, Some(&project), Some(1000), false),
                &file,
                "patele-s1",
                Some(2000),
                true
            ),
            None
        );
        // Flags after `--` are positional prompts, not options.
        let positional = argv(&["pi", "--", "--session", file.to_str().unwrap()]);
        assert_eq!(
            process_holds_session(
                &facts(&positional, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn node_entrypoint_spellings_are_recognised() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let file = bucket_file(tmp.path(), &project, "2026-01-01_patele-s1.jsonl");
        let node = argv(&[
            "node",
            "/home/u/.local/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js",
            "--session",
            file.to_str().unwrap(),
        ]);
        assert_eq!(
            process_holds_session(
                &facts(&node, None, None, false),
                &file,
                "patele-s1",
                None,
                false
            ),
            Some("--session <path>")
        );
    }
}
