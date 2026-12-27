//! Settings → 控制台: a **chat-style bash console** for the current OS user.
//!
//! A single long-lived `bash --noprofile --norc` process (stdin/stdout pipes,
//! `exec 2>&1` so stderr shares stdout's chronological stream) is driven by an
//! actor task. Each submitted command is framed with a per-command sentinel so
//! the actor knows when it finished and with which exit code; shell state
//! (`cd`, exported env, functions) survives across commands because the shell
//! process is not restarted between turns.
//!
//! The console lives entirely outside the gateway/session model: it is an
//! admin/operator-only Settings surface (bare host shell = RCE as the daemon
//! user; tenants are denied server-side). Output is streamed to the SPA over
//! SSE as chat entries; the server keeps the most recent [`CONSOLE_MAX_LINES`]
//! output lines in a bounded history (persisted at `~/.patele/console-history.json`),
//! and the browser mirrors the same cap so clearing history / reloading /
//! reconnecting all converge.
//!
//! Deliberately line/pipe based: no tmux/rmux/PTY dependency (the terminal
//! protocol is frozen maintenance-only), and no LLM involvement. Interactive
//! full-screen programs (vim/top/password prompts) are out of scope for the
//! chat transcript; line-oriented commands work as expected.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use patele_core::PatelePaths;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex as TokioMutex};
use tokio::time::MissedTickBehavior;

/// Recent shell output lines kept in the window (server + client cap).
pub const CONSOLE_MAX_LINES: usize = 10_000;
/// Byte ceiling on the same window: a command that emits no newlines
/// (`base64 /dev/urandom`) is ONE line, so the line cap alone would let it grow
/// unbounded in memory and in `console-history.json`.
pub const CONSOLE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Safety bound on one submitted command (bytes).
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;
/// Coalesce streaming output broadcasts: ~40ms or 8 KiB per SSE frame.
const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(40);
const OUTPUT_FLUSH_BYTES: usize = 8 * 1024;
const EVENT_CAPACITY: usize = 512;

static CONSOLE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleStatus {
    Running,
    #[default]
    Done,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub id: String,
    pub command: String,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub status: ConsoleStatus,
    pub started_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConsoleSnapshot {
    #[serde(default)]
    pub entries: Vec<ConsoleEntry>,
    #[serde(default)]
    pub running: Option<String>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub shell: String,
    #[serde(default)]
    pub max_lines: usize,
    /// Running totals so the streaming append path never rescans every entry.
    #[serde(skip)]
    output_lines: usize,
    #[serde(skip)]
    output_bytes: usize,
}

impl ConsoleSnapshot {
    fn recount(&mut self) {
        self.output_lines = self
            .entries
            .iter()
            .map(|e| output_line_count(&e.output))
            .sum();
        self.output_bytes = self.entries.iter().map(|e| e.output.len()).sum();
    }

    /// Drop oldest entries / trim the first entry until both the line and the
    /// byte budget hold. Uses the running counters, so a chatty command pays
    /// O(entries dropped) instead of rescanning the whole window per chunk.
    fn trim_to_budget(&mut self) {
        let mut drop_entries = 0usize;
        while (self.output_lines > CONSOLE_MAX_LINES || self.output_bytes > CONSOLE_MAX_BYTES)
            && self.entries.len() - drop_entries > 1
        {
            let entry = &self.entries[drop_entries];
            self.output_lines -= output_line_count(&entry.output);
            self.output_bytes -= entry.output.len();
            drop_entries += 1;
        }
        if drop_entries > 0 {
            self.entries.drain(..drop_entries);
        }
        let Some(first) = self.entries.first_mut() else {
            return;
        };
        if self.output_lines > CONSOLE_MAX_LINES {
            let before_lines = output_line_count(&first.output);
            let before_bytes = first.output.len();
            first.output = tail_lines(&first.output, CONSOLE_MAX_LINES);
            self.output_lines -= before_lines - output_line_count(&first.output);
            self.output_bytes -= before_bytes - first.output.len();
        }
        if self.output_bytes > CONSOLE_MAX_BYTES {
            let before_lines = output_line_count(&first.output);
            let before_bytes = first.output.len();
            first.output = tail_bytes(&first.output, CONSOLE_MAX_BYTES);
            self.output_lines -= before_lines - output_line_count(&first.output);
            self.output_bytes -= before_bytes - first.output.len();
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConsoleEvent {
    EntryStart(ConsoleEntry),
    Output { id: String, chunk: String },
    EntryDone(ConsoleEntry),
    Cleared,
    ShellChanged(String),
}

#[derive(Debug)]
pub enum ConsoleError {
    Busy(String),
    Other(String),
}

enum ConsoleControl {
    Exec {
        command: String,
        reply: oneshot::Sender<Result<String, ConsoleError>>,
    },
    Clear {
        reply: oneshot::Sender<Result<(), ConsoleError>>,
    },
    Interrupt {
        reply: oneshot::Sender<Result<bool, ConsoleError>>,
    },
}

pub struct ConsoleHandle {
    control: mpsc::UnboundedSender<ConsoleControl>,
    snapshot: Arc<StdMutex<ConsoleSnapshot>>,
    events: broadcast::Sender<ConsoleEvent>,
    cwd: Arc<StdMutex<PathBuf>>,
}

impl ConsoleHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<ConsoleEvent> {
        self.events.subscribe()
    }

    pub fn snapshot(&self) -> ConsoleSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// The bash console's current working directory (tracked after every
    /// command / `cd`); the Settings Files panel browses this root.
    pub fn cwd(&self) -> PathBuf {
        self.cwd
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub async fn exec(&self, command: String) -> Result<String, ConsoleError> {
        let (reply, rx) = oneshot::channel();
        self.control
            .send(ConsoleControl::Exec { command, reply })
            .map_err(|_| ConsoleError::Other("console worker is gone".to_string()))?;
        rx.await
            .map_err(|_| ConsoleError::Other("console worker dropped the request".to_string()))?
    }

    pub async fn clear(&self) -> Result<(), ConsoleError> {
        let (reply, rx) = oneshot::channel();
        self.control
            .send(ConsoleControl::Clear { reply })
            .map_err(|_| ConsoleError::Other("console worker is gone".to_string()))?;
        rx.await
            .map_err(|_| ConsoleError::Other("console worker dropped the request".to_string()))?
    }

    pub async fn interrupt(&self) -> Result<bool, ConsoleError> {
        let (reply, rx) = oneshot::channel();
        self.control
            .send(ConsoleControl::Interrupt { reply })
            .map_err(|_| ConsoleError::Other("console worker is gone".to_string()))?;
        rx.await
            .map_err(|_| ConsoleError::Other("console worker dropped the request".to_string()))?
    }
}

/// Lazy per-daemon manager: the bash shell is spawned only when the first
/// command is submitted. One console (admin/operator) per daemon.
pub struct ConsoleManager {
    history_path: PathBuf,
    /// Shared with the console handle once started: the shell's live cwd. Kept
    /// on the manager so the Files browser can read it WITHOUT lazily spawning
    /// a shell just to list files.
    cwd: Arc<StdMutex<PathBuf>>,
    handle: TokioMutex<Option<Arc<ConsoleHandle>>>,
}

impl ConsoleManager {
    pub fn new(paths: &PatelePaths) -> Self {
        let initial_cwd = home_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        Self {
            history_path: paths.root.join("console-history.json"),
            cwd: Arc::new(StdMutex::new(initial_cwd)),
            handle: TokioMutex::new(None),
        }
    }

    /// Current console working directory without starting the shell.
    pub fn current_cwd(&self) -> PathBuf {
        self.cwd
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub async fn handle(&self) -> Result<Arc<ConsoleHandle>, String> {
        let mut guard = self.handle.lock().await;
        if let Some(handle) = guard.as_ref() {
            return Ok(Arc::clone(handle));
        }
        let handle = ConsoleHandle::start(self.history_path.clone(), Arc::clone(&self.cwd)).await?;
        *guard = Some(Arc::clone(&handle));
        Ok(handle)
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct PersistedConsole {
    #[serde(default)]
    entries: Vec<ConsoleEntry>,
    #[serde(default)]
    shell: Option<String>,
}

impl ConsoleHandle {
    async fn start(
        history_path: PathBuf,
        cwd: Arc<StdMutex<PathBuf>>,
    ) -> Result<Arc<Self>, String> {
        let (mut entries, persisted_shell) = load_history(&history_path);
        // Entry ids (`c-N`) come from a process-global counter that restarts at
        // 1 on every daemon boot, while history persists across boots. Without
        // this, a new command reused an old row's id and live SSE frames
        // (`start`/`output`/`done`) updated the wrong historical row — the
        // console looked frozen. Keep the newest occurrence of each id and
        // advance the counter past every loaded id.
        entries = dedupe_entries_keeping_latest(entries);
        seed_console_seq(&entries);
        let shell_kind = persisted_shell
            .as_deref()
            .and_then(ShellKind::parse)
            .unwrap_or(ShellKind::Bash);
        // A command still marked running when the previous process died was cut
        // off by the daemon restart: show it honestly as an error, not a spinner
        // that will never end.
        for entry in &mut entries {
            if entry.status == ConsoleStatus::Running {
                entry.status = ConsoleStatus::Error;
                entry.finished_at = Some(now_rfc3339());
                if !entry.output.ends_with('\n') && !entry.output.is_empty() {
                    entry.output.push('\n');
                }
                entry.output.push_str("[控制台已重启，命令未完成]\n");
            }
        }
        let mut snapshot_value = ConsoleSnapshot {
            entries,
            running: None,
            user: current_user(),
            shell: shell_kind.name().to_string(),
            max_lines: CONSOLE_MAX_LINES,
            output_lines: 0,
            output_bytes: 0,
        };
        snapshot_value.recount();
        snapshot_value.trim_to_budget();
        let snapshot = Arc::new(StdMutex::new(snapshot_value));
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let actor_snapshot = Arc::clone(&snapshot);
        let actor_events = events.clone();
        let actor_cwd = Arc::clone(&cwd);
        tokio::spawn(async move {
            run_actor(
                history_path,
                actor_snapshot,
                actor_events,
                actor_cwd,
                control_rx,
            )
            .await;
        });
        Ok(Arc::new(Self {
            control: control_tx,
            snapshot,
            events,
            cwd,
        }))
    }
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".to_string())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

// ── shell actor ──────────────────────────────────────────────────────────────

enum ReaderMsg {
    Data(u64, Vec<u8>),
    Eof(u64),
}

struct ShellProc {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
}

struct RunningCmd {
    id: String,
    nonce: String,
    detect: Vec<u8>,
}

struct MarkerHit {
    exit_code: Option<i32>,
}

/// The shell interpreter backing the console. Each interpreter runs a tiny
/// driver loop that reads NUL-delimited `nonce\n<command>` frames from stdin,
/// `eval`/`source`s the command in the SAME shell process (so `cd`/exports/
/// functions persist), then prints the completion marker itself — a syntax
/// error or unmatched quote can therefore never swallow the marker and hang.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ShellKind {
    #[default]
    Bash,
    Fish,
}

/// Bash driver: `read -r -d ''` reads until NUL; the user's command is
/// `eval`ed with stdin from /dev/null and stderr merged; the driver always
/// prints the marker afterwards with the exit code.
const BASH_DRIVER: &str = r#"while IFS= read -r -d '' frame; do nonce=${frame%%$'\n'*}; cmd=${frame#*$'\n'}; eval -- "$cmd" </dev/null 2>&1; ec=$?; printf '__PATELE_DONE_%s_%d__\n' "$nonce" "$ec"; done"#;

/// Fish driver: `read -l -z` reads until NUL; the first line is the nonce, the
/// rest the command (fed to `source` via stdin pipe, which fish executes in
/// the current shell so state persists); the driver always prints the marker.
const FISH_DRIVER: &str = r#"while read -l -z frame; set parts (string split -m 1 \n -- $frame); set nonce $parts[1]; set cmd (string join \n -- $parts[2..-1]); string join \n -- $cmd | source 2>&1; set ec $status; printf '__PATELE_DONE_%s_%d__\n' $nonce $ec; end"#;

impl ShellKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "bash" => Some(Self::Bash),
            "fish" => Some(Self::Fish),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Fish => "fish",
        }
    }

    fn bin_args(self) -> (&'static str, Vec<&'static str>) {
        match self {
            Self::Bash => ("bash", vec!["--noprofile", "--norc", "-c", BASH_DRIVER]),
            Self::Fish => ("fish", vec!["--no-config", "-c", FISH_DRIVER]),
        }
    }
}

impl std::str::FromStr for ShellKind {
    type Err = ();
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw).ok_or(())
    }
}

fn binary_on_path(bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return true;
            }
        }
    }
    false
}

fn proc_cwd(proc: &ShellProc) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if let Some(pid) = proc.child.id() {
            if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
                if cwd.is_dir() {
                    return Some(cwd);
                }
            }
        }
    }
    let _ = proc;
    None
}

fn current_shell_cwd(shell: Option<&ShellProc>) -> Option<PathBuf> {
    shell.and_then(proc_cwd)
}

fn publish_cwd(shell: Option<&ShellProc>, shared: &Arc<StdMutex<PathBuf>>) {
    // When the shell process is gone (`/interrupt`, clear-while-running, EOF)
    // KEEP the last known cwd: jumping to $HOME silently moved the Files root
    // and the next command's directory.
    let next = match shell.and_then(proc_cwd) {
        Some(cwd) => Some(cwd),
        None => shared.lock().ok().map(|slot| slot.clone()),
    };
    if let Some(next) = next {
        if let Ok(mut slot) = shared.lock() {
            *slot = next;
        }
    }
}

async fn spawn_shell(
    kind: ShellKind,
    generation: u64,
    out_tx: mpsc::UnboundedSender<ReaderMsg>,
    cwd: Option<PathBuf>,
) -> Result<ShellProc, String> {
    let (bin, args) = kind.bin_args();
    if !binary_on_path(bin) {
        return Err(format!("找不到可执行文件 `{bin}` (PATH 中没有)"));
    }
    // `sh -c 'exec "$0" "$@" 2>&1'` runs the interpreter in place (no extra
    // process survives) with its stderr merged into stdout at the OS level, so
    // fish/bash parse errors land in the chat transcript too.
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("exec \"$0\" \"$@\" 2>&1")
        .arg(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // Scrub patele/pi SESSION-scoped variables the daemon inherited when it was
    // launched from an agent shell: a console command (or a `pi` started from
    // it) must not inherit another session's identity/credentials or think it
    // is running inside that agent session.
    for key in [
        "PATELE_CHAT_SID",
        "PATELE_CHAT_SECRET",
        "PATELE_CHAT_ROLE",
        "PATELE_CHAT_PROJECT",
        "PATELE_MCP_BEARER",
        "PATELE_MCP_HTTP_URL",
        "PATELE_HOOK",
        "PATELE_HOOKLESS",
        "PATELE_WEB_TOKEN",
        "PI_SESSION_FILE",
        "PI_SESSION_ID",
        "PI_MODEL",
        "PI_PROVIDER",
        "PI_REASONING_LEVEL",
    ] {
        command.env_remove(key);
    }
    if let Some(cwd) = cwd.filter(|path| path.is_dir()) {
        command.current_dir(cwd);
    } else if let Some(home) = home_dir() {
        command.current_dir(home);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("无法启动 {bin}: {err}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("{bin} stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{bin} stdout unavailable"))?;
    tokio::spawn(async move {
        let mut reader = stdout;
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = out_tx.send(ReaderMsg::Eof(generation));
                    break;
                }
                Ok(n) => {
                    if out_tx
                        .send(ReaderMsg::Data(generation, buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    Ok(ShellProc { child, stdin })
}

/// One NUL-delimited driver frame: first line = nonce, rest = user command.
fn command_payload(command: &str, nonce: &str) -> Vec<u8> {
    let mut frame = Vec::with_capacity(nonce.len() + command.len() + 2);
    frame.extend_from_slice(nonce.as_bytes());
    frame.push(b'\n');
    frame.extend_from_slice(command.as_bytes());
    frame.push(0);
    frame
}

async fn kill_shell(shell: &mut Option<ShellProc>) {
    if let Some(mut proc) = shell.take() {
        let _ = proc.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(1), proc.child.wait()).await;
    }
}

async fn run_actor(
    history_path: PathBuf,
    snapshot: Arc<StdMutex<ConsoleSnapshot>>,
    events: broadcast::Sender<ConsoleEvent>,
    cwd_shared: Arc<StdMutex<PathBuf>>,
    mut control: mpsc::UnboundedReceiver<ConsoleControl>,
) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ReaderMsg>();
    let mut shell_kind = lock_snapshot(&snapshot)
        .shell
        .parse::<ShellKind>()
        .unwrap_or(ShellKind::Bash);
    let mut shell: Option<ShellProc> = None;
    let mut generation: u64 = 0;
    let mut current: Option<RunningCmd> = None;
    let mut pending_id: Option<String> = None;
    let mut pending_out = String::new();
    let mut flush = tokio::time::interval(OUTPUT_FLUSH_INTERVAL);
    flush.set_missed_tick_behavior(MissedTickBehavior::Delay);
    flush.tick().await;

    loop {
        tokio::select! {
            ctrl = control.recv() => {
                let Some(ctrl) = ctrl else {
                    // The handle dropped (daemon shutting down / state replaced).
                    kill_shell(&mut shell).await;
                    break;
                };
                match ctrl {
                    ConsoleControl::Exec { command, reply } => {
                        if current.is_some() {
                            let _ = reply.send(Err(ConsoleError::Busy(
                                "上一条命令仍在运行，请等待完成或先点击中断".to_string(),
                            )));
                            continue;
                        }
                        let seq = CONSOLE_SEQ.fetch_add(1, Ordering::Relaxed);
                        let id = format!("c-{seq}");
                        let nonce = format!("{:x}{:x}", now_millis(), seq);
                        let entry = ConsoleEntry {
                            id: id.clone(),
                            command: command.clone(),
                            output: String::new(),
                            exit_code: None,
                            status: ConsoleStatus::Running,
                            started_at: now_rfc3339(),
                            finished_at: None,
                        };
                        {
                            let mut snap = lock_snapshot(&snapshot);
                            snap.entries.push(entry.clone());
                            snap.running = Some(id.clone());
                            snap.trim_to_budget();
                        }
                        let _ = events.send(ConsoleEvent::EntryStart(entry));

                        // A bare shell name (`fish`, `bash`, `sh`, `zsh`) means
                        // "switch the console interpreter", NOT spawn a nested
                        // interactive shell (which would read our command pipe
                        // and never return). Switch by spawning the new
                        // interpreter in the current shell's cwd, then retiring
                        // the old one; an unavailable binary keeps the old shell.
                        if let Some(target) = ShellKind::parse(command.trim()) {
                            if shell.is_some() && target == shell_kind {
                                finish_entry_status(
                                    &snapshot,
                                    &events,
                                    &id,
                                    ConsoleStatus::Done,
                                    Some(0),
                                    Some(&format!("已在 {} 控制台中\n", target.name())),
                                );
                                persist_snapshot(&history_path, &snapshot).await;
                                let _ = reply.send(Ok(id));
                                continue;
                            }
                            let cwd = current_shell_cwd(shell.as_ref());
                            match spawn_shell(target, generation + 1, out_tx.clone(), cwd).await {
                                Ok(proc) => {
                                    generation += 1;
                                    kill_shell(&mut shell).await;
                                    shell = Some(proc);
                                    publish_cwd(shell.as_ref(), &cwd_shared);
                                    shell_kind = target;
                                    {
                                        let mut snap = lock_snapshot(&snapshot);
                                        snap.shell = target.name().to_string();
                                    }
                                    let _ = events.send(ConsoleEvent::ShellChanged(
                                        target.name().to_string(),
                                    ));
                                    finish_entry_status(
                                        &snapshot,
                                        &events,
                                        &id,
                                        ConsoleStatus::Done,
                                        Some(0),
                                        Some(&format!("已切换 shell: {}\n", target.name())),
                                    );
                                    persist_snapshot(&history_path, &snapshot).await;
                                }
                                Err(err) => {
                                    finish_entry_status(
                                        &snapshot,
                                        &events,
                                        &id,
                                        ConsoleStatus::Error,
                                        None,
                                        Some(&format!("无法启动 {}: {err}\n", target.name())),
                                    );
                                    persist_snapshot(&history_path, &snapshot).await;
                                }
                            }
                            let _ = reply.send(Ok(id));
                            continue;
                        }

                        if shell.is_none() {
                            generation += 1;
                            // Re-spawn in the last known cwd, not $HOME.
                            let resume_cwd = cwd_shared.lock().ok().map(|slot| slot.clone());
                            match spawn_shell(
                                shell_kind,
                                generation,
                                out_tx.clone(),
                                resume_cwd,
                            )
                            .await
                            {
                                Ok(proc) => {
                                    shell = Some(proc);
                                    publish_cwd(shell.as_ref(), &cwd_shared);
                                }
                                Err(err) => {
                                    // Keep the entry visible as an error instead
                                    // of returning 500 (the UI already saw it start).
                                    finish_entry_status(
                                        &snapshot,
                                        &events,
                                        &id,
                                        ConsoleStatus::Error,
                                        None,
                                        Some(&format!("{err}\n")),
                                    );
                                    persist_snapshot(&history_path, &snapshot).await;
                                    let _ = reply.send(Ok(id));
                                    continue;
                                }
                            }
                        }
                        // Sentinel framing: run the user's command with stdin
                        // from /dev/null (so a command that tries to read stdin —
                        // `read`, `cat`, an interactive subshell — gets EOF and
                        // returns instead of swallowing the sentinel and hanging),
                        // merge stderr, capture `$status`/`$?`, then print a
                        // unique marker. The marker is searched anywhere in the
                        // byte stream, so commands without a trailing newline
                        // still frame cleanly.
                        let payload = command_payload(&command, &nonce);
                        let write_ok = match shell.as_mut() {
                            Some(proc) => proc.stdin.write_all(&payload).await.is_ok(),
                            None => false,
                        };
                        if !write_ok {
                            finish_entry_status(
                                &snapshot,
                                &events,
                                &id,
                                ConsoleStatus::Error,
                                None,
                                Some(&format!("[无法向 {} 写入命令]\n", shell_kind.name())),
                            );
                            kill_shell(&mut shell).await;
                            publish_cwd(None, &cwd_shared);
                            persist_snapshot(&history_path, &snapshot).await;
                            let _ = reply.send(Ok(id));
                            continue;
                        }
                        current = Some(RunningCmd {
                            id: id.clone(),
                            nonce,
                            detect: Vec::new(),
                        });
                        let _ = reply.send(Ok(id));
                    }
                    ConsoleControl::Clear { reply } => {
                        let was_running = current.take().is_some();
                        if was_running {
                            kill_shell(&mut shell).await;
                        }
                        publish_cwd(shell.as_ref(), &cwd_shared);
                        flush_pending(&events, &mut pending_out, &mut pending_id);
                        {
                            let mut snap = lock_snapshot(&snapshot);
                            snap.entries.clear();
                            snap.running = None;
                            snap.output_lines = 0;
                            snap.output_bytes = 0;
                        }
                        let _ = events.send(ConsoleEvent::Cleared);
                        persist_snapshot(&history_path, &snapshot).await;
                        let _ = reply.send(Ok(()));
                    }
                    ConsoleControl::Interrupt { reply } => {
                        let had_running = current.take();
                        if let Some(run) = had_running {
                            flush_pending(&events, &mut pending_out, &mut pending_id);
                            finish_entry_status(
                                &snapshot,
                                &events,
                                &run.id,
                                ConsoleStatus::Cancelled,
                                None,
                                Some("[已中断]\n"),
                            );
                            kill_shell(&mut shell).await;
                            publish_cwd(shell.as_ref(), &cwd_shared);
                            persist_snapshot(&history_path, &snapshot).await;
                            let _ = reply.send(Ok(true));
                        } else {
                            let _ = reply.send(Ok(false));
                        }
                    }
                }
            }
            msg = out_rx.recv() => {
                let Some(msg) = msg else { break; };
                match msg {
                    ReaderMsg::Data(gen, bytes) => {
                        if gen != generation {
                            continue;
                        }
                        let Some(run) = current.as_mut() else {
                            continue;
                        };
                        let (text, marker) = consume_shell_bytes(run, &bytes);
                        if !text.is_empty() {
                            let id = run.id.clone();
                            append_output(&snapshot, &id, &text);
                            if pending_id.as_deref() != Some(id.as_str()) {
                                flush_pending(&events, &mut pending_out, &mut pending_id);
                                pending_id = Some(id);
                            }
                            pending_out.push_str(&text);
                            if pending_out.len() >= OUTPUT_FLUSH_BYTES {
                                flush_pending(&events, &mut pending_out, &mut pending_id);
                            }
                        }
                        if let Some(hit) = marker {
                            flush_pending(&events, &mut pending_out, &mut pending_id);
                            let finished = current.take().expect("current checked above");
                            finish_entry_status(
                                &snapshot,
                                &events,
                                &finished.id,
                                ConsoleStatus::Done,
                                hit.exit_code,
                                None,
                            );
                            publish_cwd(shell.as_ref(), &cwd_shared);
                            persist_snapshot(&history_path, &snapshot).await;
                        }
                    }
                    ReaderMsg::Eof(gen) => {
                        if gen != generation {
                            continue;
                        }
                        flush_pending(&events, &mut pending_out, &mut pending_id);
                        if let Some(run) = current.take() {
                            finish_entry_status(
                                &snapshot,
                                &events,
                                &run.id,
                                ConsoleStatus::Error,
                                None,
                                Some("[bash 进程已退出]\n"),
                            );
                            persist_snapshot(&history_path, &snapshot).await;
                        }
                        kill_shell(&mut shell).await;
                        publish_cwd(None, &cwd_shared);
                    }
                }
            }
            _ = flush.tick() => {
                if !pending_out.is_empty() {
                    flush_pending(&events, &mut pending_out, &mut pending_id);
                }
            }
        }
    }
}

fn lock_snapshot(
    snapshot: &Arc<StdMutex<ConsoleSnapshot>>,
) -> std::sync::MutexGuard<'_, ConsoleSnapshot> {
    snapshot.lock().unwrap_or_else(|err| err.into_inner())
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|dur| dur.as_millis())
        .unwrap_or(0)
}

fn flush_pending(
    events: &broadcast::Sender<ConsoleEvent>,
    pending: &mut String,
    pending_id: &mut Option<String>,
) {
    if pending.is_empty() {
        return;
    }
    let chunk = std::mem::take(pending);
    if let Some(id) = pending_id.take() {
        let _ = events.send(ConsoleEvent::Output { id, chunk });
    }
}

fn append_output(snapshot: &Arc<StdMutex<ConsoleSnapshot>>, id: &str, text: &str) {
    let mut snap = lock_snapshot(snapshot);
    let position = snap.entries.iter().rposition(|entry| entry.id == id);
    if let Some(index) = position {
        let delta_lines = output_line_count_delta(&snap.entries[index].output, text);
        let before = snap.entries[index].output.len();
        snap.entries[index].output.push_str(text);
        snap.output_lines += delta_lines;
        snap.output_bytes += snap.entries[index].output.len() - before;
        snap.trim_to_budget();
    }
}

/// How many lines `output_line_count(prev + appended) - output_line_count(prev)`
/// is, without scanning `prev`.
fn output_line_count_delta(prev: &str, appended: &str) -> usize {
    if appended.is_empty() {
        return 0;
    }
    let newlines = appended.bytes().filter(|byte| *byte == b'\n').count();
    let appended_ends_nl = appended.ends_with('\n');
    if prev.is_empty() {
        newlines + usize::from(!appended_ends_nl)
    } else if !prev.ends_with('\n') {
        // Extends the open last line: it was already counted.
        (newlines + usize::from(!appended_ends_nl)).saturating_sub(1)
    } else {
        newlines + usize::from(!appended_ends_nl)
    }
}

fn finish_entry_status(
    snapshot: &Arc<StdMutex<ConsoleSnapshot>>,
    events: &broadcast::Sender<ConsoleEvent>,
    id: &str,
    status: ConsoleStatus,
    exit_code: Option<i32>,
    append_note: Option<&str>,
) {
    let entry = {
        let mut snap = lock_snapshot(snapshot);
        snap.running = None;
        let position = snap.entries.iter().rposition(|entry| entry.id == id);
        let mut finished = None;
        if let Some(index) = position {
            let entry = &mut snap.entries[index];
            entry.status = status;
            entry.exit_code = exit_code;
            entry.finished_at = Some(now_rfc3339());
            let mut added = String::new();
            if let Some(note) = append_note {
                if !entry.output.is_empty() && !entry.output.ends_with('\n') {
                    added.push('\n');
                }
                added.push_str(note);
            }
            let mut delta_lines = 0usize;
            let mut delta_bytes = 0usize;
            if !added.is_empty() {
                delta_lines = output_line_count_delta(&entry.output, &added);
                let before = entry.output.len();
                entry.output.push_str(&added);
                delta_bytes = entry.output.len() - before;
            }
            finished = Some(entry.clone());
            snap.output_lines += delta_lines;
            snap.output_bytes += delta_bytes;
        }
        snap.trim_to_budget();
        finished
    };
    if let Some(entry) = entry {
        let _ = events.send(ConsoleEvent::EntryDone(entry));
    }
}

/// Extract displayable output and an optional completion marker from a raw
/// shell stdout chunk. Marker bytes are stripped; output is ANSI/control
/// sanitized. The marker can appear anywhere (commands need not end in `\n`).
fn consume_shell_bytes(run: &mut RunningCmd, bytes: &[u8]) -> (String, Option<MarkerHit>) {
    run.detect.extend_from_slice(bytes);
    let prefix = format!("__PATELE_DONE_{}_", run.nonce);
    let prefix_b = prefix.as_bytes();
    let mut text = String::new();
    if let Some(pos) = find_subslice(&run.detect, prefix_b) {
        if pos > 0 {
            let raw: Vec<u8> = run.detect.drain(..pos).collect();
            text.push_str(&sanitize_output(&String::from_utf8_lossy(&raw)));
        }
        // `run.detect` now starts with the marker prefix.
        let after = &run.detect[prefix_b.len()..];
        if let Some(end) = find_subslice(after, b"__\n") {
            let code = std::str::from_utf8(&after[..end])
                .ok()
                .and_then(|digits| digits.trim().parse::<i32>().ok());
            let drain_len = prefix_b.len() + end + 3;
            run.detect.drain(..drain_len);
            return (text, Some(MarkerHit { exit_code: code }));
        }
        // Partial marker: wait for the rest of the bytes.
        return (text, None);
    }
    // No marker yet: hold back only the longest suffix that could be the
    // start of the marker, so partial output streams immediately.
    let keep = longest_prefix_suffix(&run.detect, prefix_b);
    // Also hold back a multibyte UTF-8 character split across pipe chunks:
    // lossy-converting a half character corrupts the transcript permanently
    // (common with CJK output at the 8 KiB read boundary).
    let utf8_tail = split_incomplete_utf8_tail(&run.detect[..run.detect.len() - keep]);
    let hold = keep + utf8_tail;
    if run.detect.len() > hold {
        let emit_len = run.detect.len() - hold;
        let raw: Vec<u8> = run.detect.drain(..emit_len).collect();
        text.push_str(&sanitize_output(&String::from_utf8_lossy(&raw)));
    }
    (text, None)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Longest suffix of `bytes` that is a prefix of `prefix` (bytes we must hold
/// in case the marker is split across chunks).
fn longest_prefix_suffix(bytes: &[u8], prefix: &[u8]) -> usize {
    let max = prefix.len().min(bytes.len());
    for len in (1..=max).rev() {
        if bytes[bytes.len() - len..] == prefix[..len] {
            return len;
        }
    }
    0
}

/// Strip ANSI escape sequences and control characters; normalize CR away
/// (progress bars overwrite) while preserving tabs/newlines for the chat code
/// block.
fn sanitize_output(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        match ch {
            '\x1b' => match chars.get(index).copied() {
                Some('[') => {
                    index += 1;
                    while index < chars.len() {
                        let c = chars[index];
                        index += 1;
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    index += 1;
                    while index < chars.len() {
                        let c = chars[index];
                        index += 1;
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.get(index) == Some(&'\\') {
                            index += 1;
                            break;
                        }
                    }
                }
                Some(_) => index += 1,
                None => {}
            },
            '\r' => {}
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

// ── bounded history (last CONSOLE_MAX_LINES output lines) ────────────────────

/// Lines in `text`, counting a trailing unterminated line: `"a\n"` = 1,
/// `"a\nb"` = 2, `""` = 0.
pub fn output_line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.bytes().filter(|byte| *byte == b'\n').count() + usize::from(!text.ends_with('\n'))
    }
}

fn tail_lines(text: &str, keep: usize) -> String {
    if keep == 0 {
        return String::new();
    }
    let total = output_line_count(text);
    if total <= keep {
        return text.to_string();
    }
    let mut drop = total - keep;
    let mut index = 0usize;
    while drop > 0 {
        match text[index..].find('\n') {
            Some(pos) => {
                index += pos + 1;
                drop -= 1;
            }
            None => return String::new(),
        }
    }
    text[index..].to_string()
}

/// Keep at most `max_bytes` bytes of the tail, cut on a char boundary.
fn tail_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

/// Number of trailing bytes that form an incomplete UTF-8 sequence (0..=3).
fn split_incomplete_utf8_tail(bytes: &[u8]) -> usize {
    let max = bytes.len().min(3);
    for back in 1..=max {
        let byte = bytes[bytes.len() - back];
        if byte & 0b1000_0000 == 0 {
            return 0; // ASCII: boundary is complete
        }
        let expected = if byte & 0b1110_0000 == 0b1100_0000 {
            2
        } else if byte & 0b1111_0000 == 0b1110_0000 {
            3
        } else if byte & 0b1111_1000 == 0b1111_0000 {
            4
        } else {
            continue; // continuation byte: keep looking for the lead
        };
        return if back < expected { back } else { 0 };
    }
    0
}

/// Keep at most `max_lines` output lines across the entries, oldest dropped
/// first. A single oversized entry keeps its newest `max_lines` lines.
pub fn enforce_cap(entries: &mut Vec<ConsoleEntry>, max_lines: usize) {
    let mut total: usize = entries
        .iter()
        .map(|entry| output_line_count(&entry.output))
        .sum();
    if total <= max_lines {
        return;
    }
    let mut drop_entries = 0usize;
    while total > max_lines && entries.len() - drop_entries > 1 {
        let lines = output_line_count(&entries[drop_entries].output);
        total = total.saturating_sub(lines);
        drop_entries += 1;
    }
    if drop_entries > 0 {
        entries.drain(..drop_entries);
    }
    if total > max_lines {
        if let Some(first) = entries.first_mut() {
            let trimmed = tail_lines(&first.output, max_lines);
            first.output = trimmed;
        }
    }
}

// ── persistence ──────────────────────────────────────────────────────────────

/// Make every entry id unique, keeping the LAST occurrence of a duplicated id
/// under its original id and re-keying older duplicates (`c-1-old2`) so the
/// whole history survives and no live SSE frame can target an old row.
fn dedupe_entries_keeping_latest(entries: Vec<ConsoleEntry>) -> Vec<ConsoleEntry> {
    let mut used: std::collections::HashSet<String> =
        entries.iter().map(|entry| entry.id.clone()).collect();
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<ConsoleEntry> = Vec::with_capacity(entries.len());
    for mut entry in entries.into_iter().rev() {
        if seen.insert(entry.id.clone()) {
            kept.push(entry);
            continue;
        }
        let mut suffix = 2usize;
        let original = entry.id.clone();
        loop {
            let candidate = format!("{original}-old{suffix}");
            if used.insert(candidate.clone()) {
                entry.id = candidate;
                break;
            }
            suffix += 1;
        }
        kept.push(entry);
    }
    kept.reverse();
    kept
}

/// Make the next minted id strictly greater than every persisted `c-N` id.
fn seed_console_seq(entries: &[ConsoleEntry]) {
    let max = entries
        .iter()
        .filter_map(|entry| entry.id.strip_prefix("c-"))
        .filter_map(|suffix| suffix.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    CONSOLE_SEQ.fetch_max(max.saturating_add(1), Ordering::Relaxed);
}

fn load_history(path: &Path) -> (Vec<ConsoleEntry>, Option<String>) {
    // Tighten an older world-readable history file to 0600 on load too.
    restrict_history_permissions(path);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (Vec::new(), None);
    };
    match serde_json::from_str::<PersistedConsole>(&raw) {
        Ok(persisted) => (persisted.entries, persisted.shell),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "console: ignoring corrupt history file");
            (Vec::new(), None)
        }
    }
}

fn write_history(path: &Path, entries: &[ConsoleEntry], shell: Option<&str>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(err) = std::fs::create_dir_all(parent) {
        tracing::warn!(path = %parent.display(), %err, "console: create history dir failed");
        return;
    }
    let body = match serde_json::to_vec(&PersistedConsole {
        entries: entries.to_vec(),
        shell: shell.map(str::to_string),
    }) {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(%err, "console: serialize history failed");
            return;
        }
    };
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if let Err(err) = write_private_file(&tmp, &body) {
        tracing::warn!(path = %tmp.display(), %err, "console: write history tmp failed");
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        tracing::warn!(path = %path.display(), %err, "console: rename history failed");
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    restrict_history_permissions(path);
}

/// The command history can contain secrets the operator typed (`export
/// API_KEY=…`): keep it readable only by the daemon user (0600), never the
/// default umask's 0644.
fn write_private_file(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    restrict_history_permissions(path);
    file.write_all(body)
}

fn restrict_history_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

async fn persist_snapshot(path: &Path, snapshot: &Arc<StdMutex<ConsoleSnapshot>>) {
    let (entries, shell) = {
        let snap = lock_snapshot(snapshot);
        (snap.entries.clone(), snap.shell.clone())
    };
    let path = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || write_history(&path, &entries, Some(&shell))).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, command: &str, output: &str) -> ConsoleEntry {
        ConsoleEntry {
            id: id.to_string(),
            command: command.to_string(),
            output: output.to_string(),
            exit_code: Some(0),
            status: ConsoleStatus::Done,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: Some("2026-01-01T00:00:01Z".to_string()),
        }
    }

    #[test]
    fn cap_keeps_the_newest_lines_and_drops_oldest_entries() {
        let mut entries = vec![
            entry("c1", "old", "a\nb\n"),
            entry("c2", "mid", "c\nd\n"),
            entry("c3", "new", "e\nf\n"),
        ];
        enforce_cap(&mut entries, 5);
        let total: usize = entries.iter().map(|e| output_line_count(&e.output)).sum();
        assert!(total <= 5, "total {total}");
        // Newest entries survive; oldest was dropped first.
        assert!(entries.iter().any(|e| e.id == "c3"));
        assert_eq!(entries.last().unwrap().id, "c3");

        // A single oversized entry keeps its newest lines only.
        let mut huge = vec![entry("c1", "seq", "l1\nl2\nl3\nl4\nl5\nl6\n")];
        enforce_cap(&mut huge, 3);
        assert_eq!(output_line_count(&huge[0].output), 3);
        assert_eq!(huge[0].output, "l4\nl5\nl6\n");
    }

    #[test]
    fn marker_framing_handles_partial_chunks_and_no_trailing_newline() {
        let mut run = RunningCmd {
            id: "c1".into(),
            nonce: "abc".into(),
            detect: Vec::new(),
        };
        let (text, hit) = consume_shell_bytes(&mut run, b"hel");
        assert_eq!(text, "hel");
        assert!(hit.is_none());

        // Command output without a trailing newline concatenated with the marker.
        let (text, hit) = consume_shell_bytes(&mut run, b"lo__PATELE_DONE_abc_");
        assert_eq!(text, "lo");
        assert!(hit.is_none());
        let (text, hit) = consume_shell_bytes(&mut run, b"7__\n");
        assert_eq!(text, "");
        assert_eq!(hit.unwrap().exit_code, Some(7));

        // Split marker prefix across chunks.
        let mut run = RunningCmd {
            id: "c2".into(),
            nonce: "xy".into(),
            detect: Vec::new(),
        };
        let (t1, h1) = consume_shell_bytes(&mut run, b"out\n__PATE");
        assert_eq!(t1, "out\n");
        assert!(h1.is_none());
        let (t2, h2) = consume_shell_bytes(&mut run, b"LE_DONE_xy_0__\n");
        assert_eq!(t2, "");
        assert_eq!(h2.unwrap().exit_code, Some(0));
    }

    #[test]
    fn sanitize_strips_ansi_and_control_sequences() {
        assert_eq!(
            sanitize_output("\x1b[31mred\x1b[0m\r\nnext\x07"),
            "red\nnext"
        );
        assert_eq!(sanitize_output("tab\there"), "tab\there");
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn multibyte_utf8_split_across_chunks_is_not_corrupted() {
        let mut run = RunningCmd {
            id: "c1".into(),
            nonce: "n".into(),
            detect: Vec::new(),
        };
        // "中文" = e4 b8 ad e6 96 87, split in the middle of the second char.
        let bytes = "中文".as_bytes();
        let (t1, _) = consume_shell_bytes(&mut run, &bytes[..4]);
        assert_eq!(t1, "中");
        let (t2, _) = consume_shell_bytes(&mut run, &bytes[4..]);
        assert_eq!(t2, "文");
    }

    #[test]
    fn output_byte_cap_trims_a_newline_less_flood() {
        let mut snap = ConsoleSnapshot::default();
        snap.entries.push(ConsoleEntry {
            id: "c1".into(),
            command: "flood".into(),
            output: String::new(),
            exit_code: None,
            status: ConsoleStatus::Running,
            started_at: "t".into(),
            finished_at: None,
        });
        snap.recount();
        let chunk = "x".repeat(64 * 1024);
        for _ in 0..(CONSOLE_MAX_BYTES / (64 * 1024) + 8) {
            let delta = output_line_count_delta(&snap.entries[0].output, &chunk);
            snap.entries[0].output.push_str(&chunk);
            snap.output_lines += delta;
            snap.output_bytes += chunk.len();
            snap.trim_to_budget();
        }
        assert!(snap.output_bytes <= CONSOLE_MAX_BYTES);
        assert_eq!(snap.output_bytes, snap.entries[0].output.len());
        assert_eq!(
            snap.output_lines,
            output_line_count(&snap.entries[0].output)
        );
    }

    #[test]
    fn incremental_line_delta_matches_the_full_count() {
        for (prev, appended) in [
            ("", "abc"),
            ("", "abc\n"),
            ("abc", "def"),
            ("abc", "\ndef"),
            ("abc\n", "def"),
            ("abc\n", "d\ne\n"),
        ] {
            let delta = output_line_count_delta(prev, appended);
            assert_eq!(
                output_line_count(prev) + delta,
                output_line_count(&format!("{prev}{appended}")),
                "prev={prev:?} appended={appended:?}"
            );
        }
    }
}

#[cfg(test)]
mod id_tests {
    use super::*;

    fn entry(id: &str) -> ConsoleEntry {
        ConsoleEntry {
            id: id.to_string(),
            command: "cmd".into(),
            output: String::new(),
            exit_code: Some(0),
            status: ConsoleStatus::Done,
            started_at: "t".into(),
            finished_at: None,
        }
    }

    #[test]
    fn duplicate_history_ids_keep_the_latest_and_rekey_older_rows() {
        let entries = vec![entry("c-1"), entry("c-2"), entry("c-1"), entry("c-3")];
        let deduped = dedupe_entries_keeping_latest(entries);
        assert_eq!(
            deduped.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["c-1-old2", "c-2", "c-1", "c-3"]
        );
        let mut unique: Vec<&str> = deduped.iter().map(|e| e.id.as_str()).collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn seq_seeding_advances_past_persisted_ids() {
        seed_console_seq(&[entry("c-7"), entry("not-an-id"), entry("c-x")]);
        let next = CONSOLE_SEQ.fetch_add(1, Ordering::Relaxed);
        assert!(next >= 8, "next id must exceed c-7, got {next}");
    }
}

#[cfg(test)]
mod secret_history_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn history_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("console-history.json");
        write_history(&path, &[], Some("bash"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "history must not be world-readable");
    }
}
