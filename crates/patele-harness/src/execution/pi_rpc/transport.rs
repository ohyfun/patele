//! Strict JSONL transport and request/response multiplexer for Pi RPC mode.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, oneshot, Mutex, Notify};

use super::protocol::{parse_event, PiEvent, PiResponse};
use super::spawn_spec::{spawn_error_message, PiSpawnSpec};

pub const MAX_JSONL_RECORD_BYTES: usize = 16 * 1024 * 1024;
const STDERR_RING_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum PiTransportEvent {
    Event(PiEvent),
    Error(String),
}

type PendingResult = Result<PiResponse, String>;
type DynWriter = Pin<Box<dyn AsyncWrite + Send>>;

pub struct PiTransport {
    writer: Mutex<Option<DynWriter>>,
    child: Mutex<Option<Child>>,
    pending: StdMutex<HashMap<String, oneshot::Sender<PendingResult>>>,
    event_tx: broadcast::Sender<PiTransportEvent>,
    startup_events: StdMutex<Option<broadcast::Receiver<PiTransportEvent>>>,
    request_seq: AtomicU64,
    alive: AtomicBool,
    closed: Notify,
    stderr_ring: Arc<StdMutex<VecDeque<u8>>>,
    /// `(project_dir, sid)` of the body record written after spawn; cleared
    /// by [`Self::close`] (an observed, explicit end), kept by
    /// [`Self::detach`].
    body_record: StdMutex<Option<(std::path::PathBuf, String)>>,
}

impl std::fmt::Debug for PiTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PiTransport")
            .field("alive", &self.is_alive())
            .finish_non_exhaustive()
    }
}

impl PiTransport {
    pub async fn connect_stdio(spec: &PiSpawnSpec) -> Result<Arc<Self>, String> {
        let mut command = Command::new(&spec.bin);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|error| spawn_error_message(&spec.bin, error))?;
        // The child is spawned with `kill_on_drop(false)`: a missing pipe must
        // kill + reap it here or it becomes an orphan/zombie.
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err("Pi child stdio pipes unavailable".to_string());
        };
        let transport = Self::from_io(stdout, stdin, Some(child));
        Self::spawn_stderr_reader(Arc::clone(&transport.stderr_ring), stderr);
        Ok(transport)
    }

    fn from_io<R, W>(reader: R, writer: W, child: Option<Child>) -> Arc<Self>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        // Sized for the coalescing window: the transport carries one record per
        // streamed token, and the pump briefly stops draining while it resolves
        // an extension-UI request or awaits completion. 256 was too small and
        // turned healthy long turns into a fatal `Lagged`.
        let (event_tx, _) = broadcast::channel(4096);
        // Subscribe before the stdout task can run. Pi emits extension
        // session_start UI (including the bridge-ready marker) before it
        // begins consuming stdin, so subscribing after spawn can lose the
        // only readiness record.
        let startup_events = event_tx.subscribe();
        let transport = Arc::new(Self {
            writer: Mutex::new(Some(Box::pin(writer))),
            child: Mutex::new(child),
            pending: StdMutex::new(HashMap::new()),
            event_tx,
            startup_events: StdMutex::new(Some(startup_events)),
            request_seq: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            closed: Notify::new(),
            stderr_ring: Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_RING_BYTES))),
            body_record: StdMutex::new(None),
        });
        Self::spawn_stdout_reader(Arc::clone(&transport), reader);
        transport
    }

    fn spawn_stdout_reader<R>(transport: Arc<Self>, mut reader: R)
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        tokio::spawn(async move {
            let mut decoder = JsonlDecoder::new(MAX_JSONL_RECORD_BYTES);
            // 64 KiB reads: a streaming turn emits one JSONL line per token,
            // so a bigger chunk means far fewer read syscalls and decoder
            // invocations. Lines are dispatched straight from the read buffer
            // (no per-record allocation).
            let mut chunk = vec![0_u8; 64 * 1024];
            let mut error: Option<String> = None;
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(count) => {
                        if let Err(err) = decoder
                            .push_with(&chunk[..count], |record| transport.dispatch_record(record))
                        {
                            error = Some(err);
                            break;
                        }
                    }
                    Err(err) => {
                        error = Some(format!("Pi stdout read failed: {err}"));
                        break;
                    }
                }
            }
            if error.is_none() {
                if let Err(err) = decoder.finish_with(|record| transport.dispatch_record(record)) {
                    error = Some(err);
                }
            }
            match error {
                Some(error) => {
                    transport.finish(error);
                    transport.reap_reader_child(true).await;
                }
                None => {
                    transport.finish("Pi child stdout reached EOF".to_string());
                    transport.reap_reader_child(false).await;
                }
            }
        });
    }

    fn spawn_stderr_reader<R>(ring: Arc<StdMutex<VecDeque<u8>>>, mut reader: R)
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        tokio::spawn(async move {
            let mut chunk = [0_u8; 4096];
            while let Ok(count) = reader.read(&mut chunk).await {
                if count == 0 {
                    return;
                }
                let mut guard = ring.lock().unwrap();
                for byte in &chunk[..count] {
                    if guard.len() == STDERR_RING_BYTES {
                        guard.pop_front();
                    }
                    guard.push_back(*byte);
                }
            }
        });
    }

    /// Dispatch one already-framed JSONL record.
    ///
    /// Hot path first: a single zero-allocation structural scan finds the
    /// top-level `"type"` and the handful of fields a given event needs. That
    /// matters because a streaming turn's wire is dominated by
    /// `message_update` token deltas: the fast path pulls only the tiny
    /// `assistantMessageEvent.delta` string out (skipping the growing `partial`
    /// snapshot), emits it as [`PiEvent::MessageDelta`], and drops the other
    /// activity records (they carry no state the adapter reads). Building a
    /// `serde_json::Value` tree for every delta (plus waking the event pump
    /// per token) was the single largest cost on the stdio bridge.
    ///
    /// Anything exotic (escaped type names, unknown event kinds, the rich
    /// rare events) falls back to [`Self::dispatch_record_slow`], which is the
    /// original generic parser — so error text, warn-once semantics and
    /// validation stay byte-identical.
    fn dispatch_record(&self, record: &[u8]) -> Result<(), String> {
        let Some(fields) = scan_top_level_fields(record) else {
            return self.dispatch_record_slow(record);
        };
        let Some(kind_raw) = fields.kind else {
            return self.dispatch_record_slow(record);
        };
        let Some(kind) = plain_json_string(kind_raw) else {
            return self.dispatch_record_slow(record);
        };
        match kind {
            b"response" => {
                let response: PiResponse = serde_json::from_slice(record)
                    .map_err(|error| format!("invalid Pi response: {error}"))?;
                self.deliver_response(response);
                Ok(())
            }
            // Streaming assistant text deltas: extract only the tiny
            // `delta` string from `assistantMessageEvent` (the sibling
            // `partial` snapshot grows with the answer and is skipped
            // structurally, never parsed). Every other streaming/activity
            // record carries nothing the adapter reads and is dropped without
            // allocating a `Value` tree or waking the event pump.
            b"message_update" => {
                if let Some(update_raw) = fields.assistant_message_event {
                    match fast_text_delta(update_raw) {
                        FastTextDelta::Delta(delta) => {
                            self.send_event(PiEvent::MessageDelta { delta })?;
                        }
                        FastTextDelta::Ignored => {}
                        FastTextDelta::Fallback => return self.dispatch_record_slow(record),
                    }
                }
                Ok(())
            }
            b"message_start"
            | b"tool_execution_update"
            | b"queue_update"
            | b"compaction_start"
            | b"summarization_retry_scheduled"
            | b"summarization_retry_attempt_start"
            | b"summarization_retry_finished"
            | b"bash_execution_update" => Ok(()),
            b"agent_start" => self.send_event(PiEvent::AgentStart),
            b"agent_settled" => self.send_event(PiEvent::AgentSettled),
            b"turn_start" => self.send_event(PiEvent::TurnStart),
            b"turn_end" => self.send_event(PiEvent::TurnEnd),
            b"agent_end" => self.send_event(PiEvent::AgentEnd {
                will_retry: raw_json_bool(fields.will_retry),
            }),
            b"auto_retry_start" => self.send_event(PiEvent::AutoRetryStart),
            b"auto_retry_end" => self.send_event(PiEvent::AutoRetryEnd {
                success: raw_json_bool(fields.success),
            }),
            b"message_end" => {
                let raw = fields
                    .message
                    .ok_or_else(|| "Pi message_end missing message".to_string())?;
                let message: Value = serde_json::from_slice(raw)
                    .map_err(|error| format!("invalid Pi message_end message: {error}"))?;
                self.send_event(PiEvent::MessageEnd { message })
            }
            b"tool_execution_start" => {
                let name = fields
                    .tool_name
                    .and_then(decode_json_string)
                    .unwrap_or_else(|| "tool".to_string());
                let args = fields
                    .args
                    .and_then(|raw| serde_json::from_slice::<Value>(raw).ok())
                    .unwrap_or(Value::Null);
                self.send_event(PiEvent::ToolExecutionStart { name, args })
            }
            b"tool_execution_end" => {
                let name = fields
                    .tool_name
                    .and_then(decode_json_string)
                    .unwrap_or_else(|| "tool".to_string());
                self.send_event(PiEvent::ToolExecutionEnd {
                    name,
                    is_error: raw_json_bool(fields.is_error),
                })
            }
            // Rare, structurally richer records keep the generic parser so
            // their exact error text stays unchanged.
            b"compaction_end" | b"extension_ui_request" | b"extension_error" => {
                self.dispatch_record_slow(record)
            }
            // Unknown event kinds: generic parse + one-time warning.
            _ => self.dispatch_record_slow(record),
        }
    }

    fn send_event(&self, event: PiEvent) -> Result<(), String> {
        let _ = self.event_tx.send(PiTransportEvent::Event(event));
        Ok(())
    }

    fn deliver_response(&self, response: PiResponse) {
        let Some(id) = response.id.clone() else {
            tracing::warn!(command = %response.command, "Pi response missing request id");
            return;
        };
        let pending = self.pending.lock().unwrap().remove(&id);
        if let Some(sender) = pending {
            let _ = sender.send(Ok(response));
        } else {
            tracing::warn!(request_id = %id, "Pi response has unknown request id");
        }
    }

    /// The original generic record parser: full `Value` deserialize + typed
    /// event parse. Used for everything the fast path does not recognise.
    fn dispatch_record_slow(&self, record: &[u8]) -> Result<(), String> {
        let value: Value = serde_json::from_slice(record)
            .map_err(|error| format!("invalid Pi JSONL record: {error}"))?;
        if value.get("type").and_then(Value::as_str) == Some("response") {
            let response: PiResponse = serde_json::from_value(value)
                .map_err(|error| format!("invalid Pi response: {error}"))?;
            self.deliver_response(response);
            return Ok(());
        }

        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("<missing>")
            .to_string();
        match parse_event(value)? {
            Some(event) => {
                let _ = self.event_tx.send(PiTransportEvent::Event(event));
            }
            None => warn_unknown_event_once(&kind),
        }
        Ok(())
    }

    fn finish(&self, error: String) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, sender) in pending {
            let _ = sender.send(Err(error.clone()));
        }
        let _ = self.event_tx.send(PiTransportEvent::Error(error));
        self.closed.notify_waiters();
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PiTransportEvent> {
        self.event_tx.subscribe()
    }

    pub fn take_startup_events(&self) -> broadcast::Receiver<PiTransportEvent> {
        self.startup_events
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| self.subscribe())
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub async fn wait_closed(&self) {
        if self.is_alive() {
            self.closed.notified().await;
        }
    }

    pub async fn request(&self, command: Value) -> Result<PiResponse, String> {
        self.request_with_timeout(command, REQUEST_TIMEOUT).await
    }

    /// [`Self::request`] with an explicit per-request timeout. The handshake
    /// uses a longer budget because a cold-started Pi can take tens of seconds
    /// to answer its first `get_state` (model/config load), and failing there
    /// reads as a hard error instead of a slow start.
    pub async fn request_with_timeout(
        &self,
        mut command: Value,
        timeout_dur: Duration,
    ) -> Result<PiResponse, String> {
        if !self.is_alive() {
            return Err("Pi child is not alive".to_string());
        }
        let id = format!(
            "patele-{}",
            self.request_seq.fetch_add(1, Ordering::Relaxed)
        );
        let object = command
            .as_object_mut()
            .ok_or_else(|| "Pi command must be a JSON object".to_string())?;
        object.insert("id".to_string(), Value::String(id.clone()));
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), sender);
        if let Err(error) = self.send(command).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(timeout_dur, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Pi request cancelled by transport shutdown".to_string()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("Pi request {id} timed out"))
            }
        }
    }

    pub async fn send(&self, command: Value) -> Result<(), String> {
        if !self.is_alive() {
            return Err("Pi child is not alive".to_string());
        }
        let mut line = serde_json::to_vec(&command)
            .map_err(|error| format!("serialize Pi command: {error}"))?;
        line.push(b'\n');
        let mut writer = self.writer.lock().await;
        match writer.as_mut() {
            Some(writer) => writer
                .as_mut()
                .write_all(&line)
                .await
                .map_err(|error| format!("write Pi request: {error}")),
            None => Err("write Pi request: Pi stdin closed".to_string()),
        }
    }

    /// The child's OS pid while the transport still holds it.
    pub async fn pid(&self) -> Option<u32> {
        self.child
            .lock()
            .await
            .as_ref()
            .and_then(|child| child.id())
    }

    /// Remember where this transport's body record lives so [`Self::close`]
    /// can clear it (and [`Self::detach`] can deliberately leave it).
    pub fn set_body_record(&self, project_dir: &std::path::Path, sid: &str) {
        if let Ok(mut slot) = self.body_record.lock() {
            *slot = Some((project_dir.to_path_buf(), sid.to_string()));
        }
    }

    /// Let go of the Pi child WITHOUT stopping it (daemon shutdown): close our
    /// stdin end, stop reading, drop the handle with no kill (the child was
    /// spawned with `kill_on_drop(false)`). The body record stays for the next
    /// daemon. Returns the child's pid.
    /// Take the writer handle without waiting forever on a stalled child: a
    /// `send()` holds the writer mutex across `write_all`, which blocks when the
    /// child stopped draining stdin. Bounded wait → give up on the handle
    /// (dropping it is the destructor's job) and proceed to the kill path.
    async fn drop_writer_bounded(&self) {
        if let Ok(mut guard) =
            tokio::time::timeout(Duration::from_millis(250), self.writer.lock()).await
        {
            guard.take();
        }
    }

    pub async fn detach(&self) -> Option<u32> {
        let pid = self.pid().await;
        self.drop_writer_bounded().await;
        self.child.lock().await.take();
        self.finish("Pi transport detached (daemon shutdown)".to_string());
        pid
    }

    pub async fn close(&self) -> Result<(), String> {
        self.drop_writer_bounded().await;
        if tokio::time::timeout(Duration::from_secs(2), self.wait_closed())
            .await
            .is_err()
        {
            let mut child = self.child.lock().await;
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
                // Never hang the caller on an unreaped child.
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
            self.finish("Pi child closed by adapter".to_string());
        }
        if let Some((project_dir, sid)) = self.body_record.lock().ok().and_then(|g| g.clone()) {
            crate::execution::session_body::clear(&project_dir, &sid);
        }
        Ok(())
    }

    pub fn stderr_tail(&self) -> String {
        let bytes: Vec<u8> = self.stderr_ring.lock().unwrap().iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn reap_reader_child(&self, terminate: bool) {
        let mut child = self.child.lock().await;
        if let Some(child) = child.as_mut() {
            if terminate {
                let _ = child.start_kill();
            }
            let _ = child.wait().await;
        }
        child.take();
    }
}

fn warn_unknown_event_once(kind: &str) {
    static WARNED: std::sync::OnceLock<StdMutex<HashSet<String>>> = std::sync::OnceLock::new();
    let warned = WARNED.get_or_init(|| StdMutex::new(HashSet::new()));
    if warned.lock().unwrap().insert(kind.to_string()) {
        tracing::warn!(event_type = kind, "ignoring unknown Pi RPC event");
    }
}

/// Top-level JSON fields the fast dispatch path reads. Every slice borrows
/// the original record bytes — no deserialization, no allocation.
#[derive(Default)]
struct TopLevelFields<'a> {
    kind: Option<&'a [u8]>,
    message: Option<&'a [u8]>,
    assistant_message_event: Option<&'a [u8]>,
    tool_name: Option<&'a [u8]>,
    args: Option<&'a [u8]>,
    is_error: Option<&'a [u8]>,
    will_retry: Option<&'a [u8]>,
    success: Option<&'a [u8]>,
}

/// Content of a plain (escape-free) JSON string literal (quotes included in
/// `raw`), or `None` when it is not a string or uses escapes (caller falls
/// back to the generic parser).
fn plain_json_string(raw: &[u8]) -> Option<&[u8]> {
    let inner = raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    (!inner.contains(&b'\\')).then_some(inner)
}

fn decode_json_string(raw: &[u8]) -> Option<String> {
    serde_json::from_slice::<String>(raw).ok()
}

/// A JSON boolean field decoded the way the generic parser reads it: only a
/// literal `true` is true; anything else (missing, other type) is false.
fn raw_json_bool(raw: Option<&[u8]>) -> bool {
    raw == Some(&b"true"[..])
}

/// Scan one JSONL record and capture the top-level fields this transport
/// consumes, while structurally validating the whole record (object shape,
/// string escapes, numbers, literals, nesting; trailing whitespace only).
/// Returns `None` when the record is not a single well-formed JSON object so
/// the caller can fall back to `serde_json` for the exact error/warn behavior.
struct Scan<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl<'a> Scan<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    /// Parse a JSON string starting at `self.pos`, returning its raw span
    /// including the surrounding quotes. Uses SIMD `memchr2` to jump
    /// between quotes/escapes, so the bulk of every record (string
    /// payloads) is skipped at memory speed.
    fn string(&mut self) -> Option<(usize, usize)> {
        let start = self.pos;
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        loop {
            let rel = memchr::memchr2(b'"', b'\\', &self.bytes[self.pos..])?;
            let stop = self.pos + rel;
            if self.bytes[self.pos..stop].iter().any(|b| *b < 0x20) {
                return None;
            }
            if self.bytes[stop] == b'"' {
                self.pos = stop + 1;
                return Some((start, stop + 1));
            }
            // Backslash escape.
            self.pos = stop + 1;
            match *self.bytes.get(self.pos)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.pos += 1,
                b'u' => {
                    let hex = self.bytes.get(self.pos + 1..self.pos + 5)?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    self.pos += 5;
                }
                _ => return None,
            }
        }
    }
    fn value(&mut self, depth: usize) -> Option<()> {
        if depth > 128 {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'"' => {
                self.string()?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_ws();
                    self.string()?;
                    self.skip_ws();
                    if self.peek()? != b':' {
                        return None;
                    }
                    self.pos += 1;
                    self.value(depth + 1)?;
                    self.skip_ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.value(depth + 1)?;
                    self.skip_ws();
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'n' => self.literal(b"null"),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }
    fn literal(&mut self, lit: &[u8]) -> Option<()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }
    fn number(&mut self) -> Option<()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(())
    }
}

fn scan_top_level_fields(record: &[u8]) -> Option<TopLevelFields<'_>> {
    let mut scan = Scan {
        bytes: record,
        pos: 0,
    };
    scan.skip_ws();
    if scan.peek()? != b'{' {
        return None;
    }
    scan.pos += 1;
    let mut fields = TopLevelFields::default();
    scan.skip_ws();
    if scan.peek() == Some(b'}') {
        scan.pos += 1;
    } else {
        loop {
            scan.skip_ws();
            let (key_start, key_end) = scan.string()?;
            let key = &record[key_start + 1..key_end - 1];
            scan.skip_ws();
            if scan.peek()? != b':' {
                return None;
            }
            scan.pos += 1;
            scan.skip_ws();
            let value_start = scan.pos;
            scan.value(0)?;
            let value_end = scan.pos;
            let value = &record[value_start..value_end];
            // Duplicate keys: the last one wins (serde_json's map semantics).
            let slot = match key {
                b"type" => Some(&mut fields.kind),
                b"message" => Some(&mut fields.message),
                b"assistantMessageEvent" => Some(&mut fields.assistant_message_event),
                b"toolName" => Some(&mut fields.tool_name),
                b"args" => Some(&mut fields.args),
                b"isError" => Some(&mut fields.is_error),
                b"willRetry" => Some(&mut fields.will_retry),
                b"success" => Some(&mut fields.success),
                _ => None,
            };
            if let Some(slot) = slot {
                *slot = Some(value);
            }
            scan.skip_ws();
            match scan.peek()? {
                b',' => scan.pos += 1,
                b'}' => {
                    scan.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    scan.skip_ws();
    if scan.pos != record.len() {
        return None;
    }
    Some(fields)
}

/// What `fast_text_delta` decided about one `assistantMessageEvent` object.
enum FastTextDelta {
    /// A non-empty text delta (the common streaming case).
    Delta(String),
    /// Not a text delta (thinking/tool-call/start/end/empty) — drop it.
    Ignored,
    /// Escaped/edge shape: let the generic parser decide, keeping fast and
    /// generic semantics byte-identical.
    Fallback,
}

#[derive(Default)]
struct UpdateFields<'a> {
    kind: Option<&'a [u8]>,
    delta: Option<&'a [u8]>,
}

/// Scan top-level `type` / `delta` of an `assistantMessageEvent` object,
/// structurally skipping everything else (including the growing `partial`
/// message snapshot). `None` = fall back to the generic parser (escaped key).
fn scan_update_fields(raw: &[u8]) -> Option<UpdateFields<'_>> {
    let mut scan = Scan { bytes: raw, pos: 0 };
    scan.skip_ws();
    if scan.peek() != Some(b'{') {
        // Non-object (valid JSON already): generic `Value::get` finds nothing.
        return Some(UpdateFields::default());
    }
    scan.pos += 1;
    let mut fields = UpdateFields::default();
    scan.skip_ws();
    if scan.peek() == Some(b'}') {
        return Some(fields);
    }
    loop {
        scan.skip_ws();
        let (key_start, key_end) = scan.string()?;
        let key = &raw[key_start + 1..key_end - 1];
        if key.contains(&b'\\') {
            return None;
        }
        scan.skip_ws();
        if scan.peek() != Some(b':') {
            return None;
        }
        scan.pos += 1;
        scan.skip_ws();
        let value_start = scan.pos;
        scan.value(0)?;
        let value_end = scan.pos;
        let value = &raw[value_start..value_end];
        match key {
            b"type" => fields.kind = Some(value),
            b"delta" => fields.delta = Some(value),
            _ => {}
        }
        scan.skip_ws();
        match scan.peek() {
            Some(b',') => scan.pos += 1,
            Some(b'}') => return Some(fields),
            _ => return None,
        }
    }
}

/// Fast decode of `assistantMessageEvent`: a `text_delta` with a non-empty
/// string `delta` becomes [`FastTextDelta::Delta`]; any other shape is
/// ignored exactly like the generic parser's `Activity` mapping.
fn fast_text_delta(raw: &[u8]) -> FastTextDelta {
    let Some(fields) = scan_update_fields(raw) else {
        return FastTextDelta::Fallback;
    };
    let Some(kind_raw) = fields.kind else {
        return FastTextDelta::Ignored;
    };
    let Some(kind) = plain_json_string(kind_raw) else {
        return FastTextDelta::Fallback;
    };
    if kind != b"text_delta" {
        return FastTextDelta::Ignored;
    }
    let Some(delta_raw) = fields.delta else {
        return FastTextDelta::Ignored;
    };
    match decode_json_string(delta_raw) {
        Some(delta) if !delta.is_empty() => FastTextDelta::Delta(delta),
        _ => FastTextDelta::Ignored,
    }
}

#[derive(Debug)]
struct JsonlDecoder {
    buffer: Vec<u8>,
    max_record_bytes: usize,
}

impl JsonlDecoder {
    fn new(max_record_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            max_record_bytes,
        }
    }

    fn oversize(&self) -> String {
        format!("Pi JSONL record exceeds {} bytes", self.max_record_bytes)
    }

    /// Frame `chunk` into JSONL records and hand each one to `on_record` as a
    /// borrow (no per-record allocation). When no partial line is carried
    /// over, complete lines are dispatched directly out of `chunk`; otherwise
    /// the carried tail is prepended once and the leftover copied back at the
    /// end of the call (one small memmove per chunk, not per line).
    fn push_with<F>(&mut self, chunk: &[u8], mut on_record: F) -> Result<(), String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if self.buffer.is_empty() {
            let mut start = 0usize;
            while let Some(rel) = memchr::memchr(b'\n', &chunk[start..]) {
                let end = start + rel;
                if end - start > self.max_record_bytes {
                    return Err(self.oversize());
                }
                let mut line = &chunk[start..end];
                if line.last() == Some(&b'\r') {
                    line = &line[..line.len() - 1];
                }
                if !line.is_empty() {
                    on_record(line)?;
                }
                start = end + 1;
            }
            if start < chunk.len() {
                let tail = &chunk[start..];
                if tail.len() > self.max_record_bytes {
                    return Err(self.oversize());
                }
                self.buffer.extend_from_slice(tail);
            }
            return Ok(());
        }

        self.buffer.extend_from_slice(chunk);
        let mut consumed = 0usize;
        while let Some(rel) = memchr::memchr(b'\n', &self.buffer[consumed..]) {
            let end = consumed + rel;
            if end - consumed > self.max_record_bytes {
                return Err(self.oversize());
            }
            let mut line = &self.buffer[consumed..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if !line.is_empty() {
                on_record(line)?;
            }
            consumed = end + 1;
        }
        if consumed > 0 {
            self.buffer.drain(..consumed);
        }
        if self.buffer.len() > self.max_record_bytes {
            return Err(self.oversize());
        }
        Ok(())
    }

    fn finish_with<F>(&mut self, on_record: F) -> Result<(), String>
    where
        F: FnOnce(&[u8]) -> Result<(), String>,
    {
        if self.buffer.len() > self.max_record_bytes {
            return Err(self.oversize());
        }
        if self.buffer.is_empty() {
            return Ok(());
        }
        let mut record = std::mem::take(&mut self.buffer);
        if record.last() == Some(&b'\r') {
            record.pop();
        }
        if record.is_empty() {
            Ok(())
        } else {
            on_record(&record)
        }
    }

    /// Test-facing convenience wrapper over [`Self::push_with`].
    #[cfg(test)]
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let mut records = Vec::new();
        self.push_with(chunk, |line| {
            records.push(line.to_vec());
            Ok(())
        })?;
        Ok(records)
    }

    /// Test-facing convenience wrapper over [`Self::finish_with`].
    #[cfg(test)]
    fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let mut records = Vec::new();
        self.finish_with(|line| {
            records.push(line.to_vec());
            Ok(())
        })?;
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn strict_jsonl_handles_fragmentation_crlf_unicode_and_final_record() {
        let mut decoder = JsonlDecoder::new(1024);
        let mut got = decoder.push(b"{\"v\":\"a\xe2\x80").unwrap();
        got.extend(
            decoder
                .push(b"\xa8b\xe2\x80\xa9c\"}\r\n{\"v\":2}\n{\"v\":3}")
                .unwrap(),
        );
        got.extend(decoder.finish().unwrap());
        assert_eq!(got.len(), 3);
        let first: Value = serde_json::from_slice(&got[0]).unwrap();
        assert_eq!(first["v"], "a\u{2028}b\u{2029}c");
        assert_eq!(serde_json::from_slice::<Value>(&got[2]).unwrap()["v"], 3);
    }

    #[test]
    fn strict_jsonl_rejects_oversize_record() {
        let mut decoder = JsonlDecoder::new(4);
        assert!(decoder.push(b"12345").unwrap_err().contains("exceeds"));
    }

    #[tokio::test]
    async fn muxes_out_of_order_responses_interleaved_with_events() {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let transport = PiTransport::from_io(client_read, client_write, None);
        let mut events = transport.subscribe();
        tokio::spawn(async move {
            let (server_read, mut server_write) = tokio::io::split(server);
            let mut lines = BufReader::new(server_read).lines();
            let first: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let second: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            server_write
                .write_all(b"{\"type\":\"future_event\",\"value\":1}\n")
                .await
                .unwrap();
            server_write
                .write_all(b"{\"type\":\"response\",\"id\":\"ghost\",\"command\":\"ghost\",\"success\":true}\n")
                .await
                .unwrap();
            server_write
                .write_all(b"{\"type\":\"agent_start\"}\n")
                .await
                .unwrap();
            server_write
                .write_all(
                    format!("{{\"type\":\"response\",\"id\":{},\"command\":\"two\",\"success\":true}}\n", second["id"]).as_bytes(),
                )
                .await
                .unwrap();
            server_write
                .write_all(
                    format!("{{\"type\":\"response\",\"id\":{},\"command\":\"one\",\"success\":true}}\n", first["id"]).as_bytes(),
                )
                .await
                .unwrap();
        });
        let (one, two) = future::join(
            transport.request(json!({"type":"one"})),
            transport.request(json!({"type":"two"})),
        )
        .await;
        assert_eq!(one.unwrap().command, "one");
        assert_eq!(two.unwrap().command, "two");
        assert!(matches!(
            events.recv().await.unwrap(),
            PiTransportEvent::Event(PiEvent::AgentStart)
        ));
    }

    #[tokio::test]
    async fn invalid_json_is_a_protocol_error() {
        let (client, _server) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(client);
        let transport = PiTransport::from_io(read, write, None);
        assert!(transport
            .dispatch_record(b"{not-json")
            .unwrap_err()
            .contains("invalid Pi JSONL"));
    }

    #[tokio::test]
    async fn stderr_ring_is_bounded_and_fully_drained() {
        let (reader, mut writer) = tokio::io::duplex(4096);
        let ring = Arc::new(StdMutex::new(VecDeque::new()));
        PiTransport::spawn_stderr_reader(Arc::clone(&ring), reader);
        let payload = vec![b'x'; STDERR_RING_BYTES + 8192];
        writer.write_all(&payload).await.unwrap();
        writer.shutdown().await.unwrap();
        for _ in 0..100 {
            if ring.lock().unwrap().len() == STDERR_RING_BYTES {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(ring.lock().unwrap().len(), STDERR_RING_BYTES);
    }

    #[tokio::test]
    async fn eof_fails_every_pending_request() {
        let (client, server) = tokio::io::duplex(4096);
        let (client_read, client_write) = tokio::io::split(client);
        let transport = PiTransport::from_io(client_read, client_write, None);
        tokio::spawn(async move {
            let (server_read, _) = tokio::io::split(server);
            let mut lines = BufReader::new(server_read).lines();
            let _ = lines.next_line().await;
        });
        let result = transport.request(json!({"type":"never"})).await;
        assert!(result.unwrap_err().contains("EOF"));
    }

    /// Run one record through either the fast or the generic path and return
    /// `(result, delivered events)` in a comparable string form.
    fn dispatch_one(record: &[u8], slow: bool) -> (Result<(), String>, Vec<String>) {
        let (client, _server) = tokio::io::duplex(64);
        let (read, write) = tokio::io::split(client);
        let transport = PiTransport::from_io(read, write, None);
        let mut rx = transport.subscribe();
        let result = if slow {
            transport.dispatch_record_slow(record)
        } else {
            transport.dispatch_record(record)
        };
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(format!("{event:?}"));
        }
        (result, events)
    }

    /// The fast path must be byte-for-byte equivalent to the generic parser on
    /// every event kind this adapter consumes — same events, same errors.
    #[tokio::test]
    async fn fast_dispatch_matches_the_generic_parser_on_every_event_kind() {
        let records: Vec<Vec<u8>> = vec![
            json!({"type":"agent_start"}).to_string().into_bytes(),
            json!({"type":"agent_end","messages":[],"willRetry":true})
                .to_string()
                .into_bytes(),
            json!({"type":"agent_end","willRetry":false})
                .to_string()
                .into_bytes(),
            json!({"type":"agent_end"}).to_string().into_bytes(),
            json!({"type":"agent_end","willRetry":"yes"})
                .to_string()
                .into_bytes(),
            json!({"type":"agent_settled","aborted":false})
                .to_string()
                .into_bytes(),
            json!({"type":"turn_start"}).to_string().into_bytes(),
            json!({"type":"turn_end"}).to_string().into_bytes(),
            json!({"type":"auto_retry_start"}).to_string().into_bytes(),
            json!({"type":"auto_retry_end","success":true})
                .to_string()
                .into_bytes(),
            json!({"type":"auto_retry_end"}).to_string().into_bytes(),
            json!({
                "type":"message_end",
                "message":{"role":"assistant","content":[{"type":"text","text":"hi \\u00e9 \"q\""}],"usage":{"input":1,"output":2,"cost":{"total":0.5}}}
            })
            .to_string()
            .into_bytes(),
            json!({"type":"message_end"})
                .to_string()
                .into_bytes(),
            json!({
                "type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"ls -la","nested":{"a":[1,2,3]}}
            })
            .to_string()
            .into_bytes(),
            json!({"type":"tool_execution_start","args":null})
                .to_string()
                .into_bytes(),
            json!({"type":"tool_execution_start","toolName":7})
                .to_string()
                .into_bytes(),
            json!({"type":"tool_execution_end","toolName":"bash","isError":true})
                .to_string()
                .into_bytes(),
            json!({"type":"tool_execution_end","isError":"nope"})
                .to_string()
                .into_bytes(),
            // Rich/rare records (generic path) + unknown kind + dropped kinds.
            json!({"type":"compaction_end","result":{"usage":{"input":3,"output":4}}})
                .to_string()
                .into_bytes(),
            json!({"type":"extension_error","event":"session_start","error":"boom"})
                .to_string()
                .into_bytes(),
            json!({"type":"extension_ui_request","id":"x","method":"input","title":"t"})
                .to_string()
                .into_bytes(),
            json!({"type":"future_event","value":1})
                .to_string()
                .into_bytes(),
            // Streaming text deltas: both paths emit the same MessageDelta.
            json!({
                "type":"message_update",
                "message":{"role":"assistant","content":[{"type":"text","text":"Hello "}]},
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hello ","partial":{"role":"assistant","content":[{"type":"text","text":"Hello "}]}}
            })
            .to_string()
            .into_bytes(),
            json!({
                "type":"message_update",
                "assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"hmm"}
            })
            .to_string()
            .into_bytes(),
            json!({
                "type":"message_update",
                "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":""}
            })
            .to_string()
            .into_bytes(),
            json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":7}})
                .to_string()
                .into_bytes(),
            // Escaped type string forces the generic fallback on both sides.
            br#"{"type":"message_update","assistantMessageEvent":{"type":"text\u005fdelta","delta":"ok"}}"#
                .to_vec(),
            json!({"type":"message_update"}).to_string().into_bytes(),
            json!({"type":"message_update","assistantMessageEvent":"nope"})
                .to_string()
                .into_bytes(),
            json!({"type":"message_start","message":{"role":"assistant","content":[]}})
                .to_string()
                .into_bytes(),
            json!({"type":"tool_execution_update"}).to_string().into_bytes(),
        ];
        for record in &records {
            let fast = dispatch_one(record, false);
            let (slow_result, slow_events) = dispatch_one(record, true);
            // Pure-activity records are intentionally dropped by the fast path
            // (the translator ignores `PiEvent::Activity`; broadcasting them is
            // noise). Everything else — including `MessageDelta` — must match.
            let slow = (
                slow_result,
                slow_events
                    .into_iter()
                    .filter(|event| event != "Event(Activity)")
                    .collect::<Vec<_>>(),
            );
            let text = String::from_utf8_lossy(record);
            assert_eq!(fast, slow, "fast/slow diverged on {text}");
        }
    }

    /// Streaming records: assistant text deltas reach the pump as
    /// `MessageDelta`; every other activity record is validated and dropped
    /// (they carry no state the adapter reads and used to flood the broadcast
    /// channel).
    #[tokio::test]
    async fn streaming_text_deltas_are_emitted_and_other_activity_is_dropped() {
        let delta = json!({
            "type":"message_update",
            "usage":{"input":10,"output":1},
            "assistantMessageEvent":{
                "type":"text_delta","contentIndex":0,"delta":"Hello ",
                "partial":{"role":"assistant","content":[{"type":"text","text":"Hello "}]}
            }
        })
        .to_string();
        for slow in [false, true] {
            let (result, events) = dispatch_one(delta.as_bytes(), slow);
            assert_eq!(result, Ok(()));
            assert!(
                events
                    .iter()
                    .any(|event| event.contains("MessageDelta") && event.contains("Hello ")),
                "text delta must be broadcast (slow={slow}): {events:?}"
            );
        }

        // Thinking deltas and other activity records are dropped silently.
        let thinking = json!({
            "type":"message_update",
            "assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"hmm"}
        })
        .to_string();
        let (result, events) = dispatch_one(thinking.as_bytes(), false);
        assert_eq!(result, Ok(()));
        assert!(events.is_empty(), "thinking delta dropped: {events:?}");

        let message_start =
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}).to_string();
        let (result, events) = dispatch_one(message_start.as_bytes(), false);
        assert_eq!(result, Ok(()));
        assert!(events.is_empty(), "message_start dropped: {events:?}");

        // Malformed JSON still fails even when the type is an ignored one —
        // the structural scan validates the whole record.
        let malformed = br#"{"type":"message_update","assistantMessageEvent":}"#;
        let (fast, fast_events) = dispatch_one(malformed, false);
        let (slow, slow_events) = dispatch_one(malformed, true);
        assert!(
            fast.is_err(),
            "malformed activity must stay a protocol error"
        );
        assert!(fast_events.is_empty() && slow_events.is_empty());
        assert_eq!(
            fast.unwrap_err().split(" at line").next(),
            slow.unwrap_err().split(" at line").next(),
        );
    }

    /// Responses take the single-parse path and still resolve their pending
    /// request; malformed response JSON keeps the generic error text.
    #[tokio::test]
    async fn response_fast_path_resolves_pending_requests_like_the_generic_path() {
        let record = json!({
            "type":"response","id":"patele-7","command":"get_state","success":true,"data":{"sessionId":"patele-s1"}
        })
        .to_string();
        for slow in [false, true] {
            let (client, _server) = tokio::io::duplex(64);
            let (read, write) = tokio::io::split(client);
            let transport = PiTransport::from_io(read, write, None);
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            transport
                .pending
                .lock()
                .unwrap()
                .insert("patele-7".to_string(), tx);
            let result = if slow {
                transport.dispatch_record_slow(record.as_bytes())
            } else {
                transport.dispatch_record(record.as_bytes())
            };
            assert_eq!(result, Ok(()));
            let response = rx.try_recv().expect("response delivered").unwrap();
            assert_eq!(response.command, "get_state");
            assert_eq!(response.data.unwrap()["sessionId"], "patele-s1");
        }

        let bad = br#"{"type":"response","id":"x","success":true}"#;
        let (fast, _) = dispatch_one(bad, false);
        let (slow, _) = dispatch_one(bad, true);
        assert!(fast.unwrap_err().starts_with("invalid Pi response:"));
        assert!(slow.unwrap_err().starts_with("invalid Pi response:"));
    }

    /// Structural scanner edge cases: unicode escapes, nested braces inside
    /// strings, non-first `type`, whitespace, and rejection of trailing junk.
    #[test]
    fn fast_scanner_handles_nested_strings_ordering_and_rejects_trailing_junk() {
        let record = br#" { "outer" : { "type" : "nested", "text" : "a \"quoted\" ] } {" } , "type" : "turn_start" } "#;
        // Parsed: top-level `type` is "turn_start" (nested "type" belongs to the
        // inner object); the escaped quote/brace in the string must not confuse
        // the scanner.
        let fields = scan_top_level_fields(record).expect("scan");
        assert_eq!(
            plain_json_string(fields.kind.unwrap()),
            Some(&b"turn_start"[..])
        );

        // Unicode escape inside a string value and a top-level type that uses
        // a unicode escape is left to the generic parser.
        let escaped_kind = br#"{"type":"message\u005fupdate"}"#;
        let fields = scan_top_level_fields(escaped_kind).expect("scan");
        assert!(plain_json_string(fields.kind.unwrap()).is_none());

        // Trailing garbage / truncated objects are rejected by the scan.
        for bad in [
            &br#"{"type":"turn_start"} trailing"#[..],
            &br#"{"type":"turn_start""#[..],
            &br#"{"type":"turn_start",}"#[..],
            &br#"{"type":"turn_start", "n": 01}"#[..],
            &br#"{"type":"turn_start", "s": "unterminated}"#[..],
            &br#"{"type":"turn_start", "s": "bad \x escape"}"#[..],
            &br#"{"type":"turn_start", "n": [1, 2}"#[..],
        ] {
            assert!(
                scan_top_level_fields(bad).is_none(),
                "scanner must reject {}",
                String::from_utf8_lossy(bad)
            );
        }

        // Duplicate keys: the last one wins, like serde_json's map.
        let dup = br#"{"type":"agent_start","type":"agent_settled"}"#;
        let fields = scan_top_level_fields(dup).expect("scan");
        assert_eq!(
            plain_json_string(fields.kind.unwrap()),
            Some(&b"agent_settled"[..])
        );
    }

    /// `push_with` frames lines across arbitrary chunk boundaries without
    /// copying each record: partial tails carry over, CRLF is stripped, the
    /// trailing record without a newline arrives via `finish_with`, and a
    /// closure/dispatch error aborts the read.
    #[test]
    fn push_with_streams_records_across_chunk_boundaries() {
        let payload = b"{\"a\":1}\r\n{\"b\":2}\n{\"c\":3}";
        let mut decoder = JsonlDecoder::new(1024);
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut on_record = |line: &[u8]| {
            got.push(line.to_vec());
            Ok(())
        };
        // Feed one byte at a time: every line splits across chunks.
        for byte in payload {
            decoder.push_with(&[*byte], &mut on_record).unwrap();
        }
        decoder
            .finish_with(|line| {
                got.push(line.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            got,
            vec![
                b"{\"a\":1}".to_vec(),
                b"{\"b\":2}".to_vec(),
                b"{\"c\":3}".to_vec()
            ]
        );

        // A closure error aborts the framing and surfaces to the caller.
        let mut decoder = JsonlDecoder::new(1024);
        let mut seen = 0usize;
        let err = decoder
            .push_with(b"one\ntwo\nthree\n", |_| {
                seen += 1;
                if seen == 2 {
                    Err("boom".to_string())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(err, "boom");

        // Oversize records are still rejected on both paths.
        let mut decoder = JsonlDecoder::new(4);
        assert!(decoder.push_with(b"12345", |_| Ok(())).is_err());
        let mut decoder = JsonlDecoder::new(4);
        decoder.push_with(b"12", |_| Ok(())).unwrap();
        assert!(decoder.push_with(b"345", |_| Ok(())).is_err());
    }
}
