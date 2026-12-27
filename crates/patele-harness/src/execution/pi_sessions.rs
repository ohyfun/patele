//! Read-only discovery of Pi's own native session files for a workspace.
//!
//! Pi stores append-only JSONL session transcripts under
//! `<PI_CODING_AGENT_DIR>/sessions/--<encoded-cwd>--/<timestamp>_<id>.jsonl`
//! (default agent dir: `~/.pi/agent`). A workspace can therefore already have
//! sessions created directly by `pi`; patele lists and adopts them so the web
//! rail mirrors `pi /resume` for that directory.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::Value;

/// One Pi native session discovered for a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionFile {
    /// Absolute path to the `.jsonl` transcript.
    pub path: PathBuf,
    /// Pi's session header id.
    pub id: String,
    /// Header cwd (empty for very old sessions).
    pub cwd: String,
    pub created_at: String,
    pub last_active: String,
    pub title: Option<String>,
    pub first_message: String,
    /// Count of user/assistant message entries ("turns" estimate).
    pub turn_count: u64,
    /// Last observed canonical `provider/model`, if any.
    pub observed_model: Option<String>,
}

/// Pi's agent config directory (`PI_CODING_AGENT_DIR`, default
/// `~/.pi/agent`). Read live on every call, matching Pi's own config lookup.
pub fn pi_agent_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed == "~" {
                if let Some(home) = dirs::home_dir() {
                    return home;
                }
            } else if let Some(rest) = trimmed.strip_prefix("~/") {
                if let Some(home) = dirs::home_dir() {
                    return home.join(rest);
                }
            }
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".pi")
        .join("agent")
}

/// Root directory containing Pi's per-cwd session buckets.
pub fn pi_sessions_root() -> PathBuf {
    pi_agent_dir().join("sessions")
}

/// Pi's cwd-to-bucket encoding: strip one leading slash/backslash, replace
/// `/`, `\` and `:` with `-`, wrap in `--…--`.
pub fn encode_cwd(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let stripped = raw
        .strip_prefix('/')
        .or_else(|| raw.strip_prefix('\\'))
        .unwrap_or(&raw);
    let safe: String = stripped
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '-'
            } else {
                c
            }
        })
        .collect();
    format!("--{safe}--")
}

/// Candidate bucket directories for `cwd` (raw normalized path and, when it
/// differs, the canonical symlink-resolved path).
pub fn session_dirs_for_cwd(cwd: &Path) -> Vec<PathBuf> {
    let root = pi_sessions_root();
    let mut dirs = Vec::new();
    let mut push = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    let normalized: PathBuf = cwd.components().collect();
    push(root.join(encode_cwd(&normalized)));
    if let Ok(canonical) = cwd.canonicalize() {
        push(root.join(encode_cwd(&canonical)));
    }
    dirs
}

/// List all readable Pi native sessions for `cwd`, newest activity first.
pub fn list_pi_sessions(cwd: &Path) -> Vec<PiSessionFile> {
    list_pi_sessions_in(&pi_sessions_root(), cwd)
}

/// Parsed-transcript cache keyed by path + `(len, mtime_ns)`.
///
/// `list_pi_sessions_in` used to read and `serde_json`-parse EVERY `.jsonl`
/// line in the workspace bucket on every call, and every `/api/v1/rail` poll
/// calls it. One 9 MB transcript made a rail poll take ~600 ms *while holding
/// the gateway mutex*, stalling every other gateway operation. Transcripts are
/// append-only, so `(len, mtime_ns)` is a complete change key: an unchanged
/// file is answered from memory.
#[derive(Clone)]
struct CachedPiSession {
    len: u64,
    mtime_ns: u128,
    parsed: Option<PiSessionFile>,
}

fn pi_session_cache() -> &'static Mutex<HashMap<PathBuf, CachedPiSession>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedPiSession>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|dur| dur.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime_ns))
}

/// [`parse_pi_session_file`] with the `(len, mtime_ns)` memo in front of it.
/// A torn or unreadable file is re-parsed on the next call, never cached as
/// a lasting failure (its stamp changes once written).
pub fn parse_pi_session_file_cached(path: &Path) -> Option<PiSessionFile> {
    let Some((len, mtime_ns)) = file_stamp(path) else {
        return parse_pi_session_file(path);
    };
    if let Ok(cache) = pi_session_cache().lock() {
        if let Some(entry) = cache.get(path) {
            if entry.len == len && entry.mtime_ns == mtime_ns {
                return entry.parsed.clone();
            }
        }
    }
    let parsed = parse_pi_session_file(path);
    if parsed.is_some() {
        if let Ok(mut cache) = pi_session_cache().lock() {
            // Bounded: a long-lived daemon sees many transcripts over time.
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(
                path.to_path_buf(),
                CachedPiSession {
                    len,
                    mtime_ns,
                    parsed: parsed.clone(),
                },
            );
        }
    }
    parsed
}

/// The Pi session bucket directories for `cwd` (normalized + canonicalized
/// spellings). Shared by the full listing and the cheap filename lookup.
pub fn pi_session_bucket_dirs(sessions_root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let normalized: PathBuf = cwd.components().collect();
    dirs.push(sessions_root.join(encode_cwd(&normalized)));
    if let Ok(canonical) = cwd.canonicalize() {
        let dir = sessions_root.join(encode_cwd(&canonical));
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Find a Pi transcript file for one of `wanted_ids` by its filename
/// (`<timestamp>_<id>.jsonl`, or `<id>.jsonl`). Pi names every transcript this
/// way, so this avoids parsing/statting every file in the bucket when only the
/// path for one session is needed (title sync, turn sync, CLI guard).
pub fn find_pi_session_file_by_name(
    sessions_root: &Path,
    cwd: &Path,
    wanted_ids: &[String],
) -> Option<PathBuf> {
    if wanted_ids.is_empty() {
        return None;
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    for dir in pi_session_bucket_dirs(sessions_root, cwd) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = file_name.strip_suffix(".jsonl") else {
                continue;
            };
            let matched = wanted_ids.iter().any(|id| {
                !id.is_empty()
                    && (stem == id
                        || stem
                            .strip_suffix(id)
                            .is_some_and(|prefix| prefix.ends_with('_')))
            });
            if matched {
                matches.push(path);
            }
        }
    }
    // Newest filename first (Pi prefixes filenames with an ISO timestamp).
    matches.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    matches.into_iter().next()
}

/// Warm both per-transcript caches (summary parse + `session_info` name scan)
/// for one workspace in the background at daemon start. Cold scans of large
/// transcripts are otherwise paid inside the gateway lock on the first rail.
pub fn warm_pi_session_caches(cwd: &Path) {
    for session in list_pi_sessions(cwd) {
        let _ = latest_pi_session_name(&session.path);
    }
}

/// [`list_pi_sessions`] against an explicit sessions root (testable without
/// touching the process environment).
pub fn list_pi_sessions_in(sessions_root: &Path, cwd: &Path) -> Vec<PiSessionFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let dirs = pi_session_bucket_dirs(sessions_root, cwd);
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !seen.insert(canonical.clone()) {
                continue;
            }
            if let Some(session) = parse_pi_session_file_cached(&canonical) {
                out.push(session);
            }
        }
    }
    out.sort_by(|a, b| {
        b.last_active
            .cmp(&a.last_active)
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Whether an imported Pi attachment is an inline image or a file-path call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiAttachmentKind {
    Image,
    File,
}

/// One piece of media referenced by a reconstructed Pi transcript turn.
///
/// Inline Pi image blocks already carry decoded bytes; `chat_send_file` tool
/// calls carry the agent-supplied source path and are matched to the copy the
/// live turn staged into `.patele/uploads/` (or restaged on import).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiTranscriptAttachment {
    pub name: String,
    pub bytes: Option<Vec<u8>>,
    pub source_path: Option<PathBuf>,
    pub kind: PiAttachmentKind,
    pub ts: DateTime<Utc>,
}

/// One imported conversation turn reconstructed from Pi's transcript tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiTranscriptTurn {
    pub user: String,
    pub assistant: String,
    pub ts: DateTime<Utc>,
    pub attachments: Vec<PiTranscriptAttachment>,
}

/// Reconstruct the active-branch conversation turns from a Pi JSONL file.
///
/// Pi stores entries as a tree (`id`/`parentId`); the active branch is the
/// chain from the last entry back to its root. User/assistant text, inline
/// image blocks, and `chat_send_file` calls are mirrored into patele's
/// transcript so re-imported sessions keep their text and media.
pub fn pi_session_turns(path: &Path) -> Vec<PiTranscriptTurn> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut entries: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut last_id: Option<String> = None;
    let mut reader = reader;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let Ok(read) = reader.read_until(b'\n', &mut raw) else {
            break;
        };
        if read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session") {
            continue;
        }
        let idx = entries.len();
        if let Some(id) = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            by_id.insert(id.to_string(), idx);
            last_id = Some(id.to_string());
        }
        entries.push(value);
    }
    // Active branch: last entry -> parentId -> ... -> root. Legacy linear
    // files (or hand-written fixtures) may omit parentId entirely; in that
    // case fall back to file order rather than keeping only the last entry.
    let active: Vec<Value> = if let Some(mut cursor) = last_id {
        let leaf_has_parent = by_id
            .get(&cursor)
            .and_then(|&idx| entries[idx].get("parentId"))
            .and_then(Value::as_str)
            .is_some_and(|parent| !parent.is_empty());
        if !leaf_has_parent && entries.len() > 1 {
            entries
        } else {
            let mut chain = Vec::new();
            let mut guard = 0usize;
            loop {
                guard += 1;
                if guard > entries.len() + 1 {
                    break;
                }
                let Some(&idx) = by_id.get(&cursor) else {
                    break;
                };
                let entry = &entries[idx];
                chain.push(entry.clone());
                match entry.get("parentId").and_then(Value::as_str) {
                    Some(parent) if !parent.is_empty() => cursor = parent.to_string(),
                    _ => break,
                }
            }
            chain.reverse();
            if chain.is_empty() || (chain.len() == 1 && entries.len() > 1) {
                entries
            } else {
                chain
            }
        }
    } else {
        entries
    };

    let mut turns: Vec<PiTranscriptTurn> = Vec::new();
    let mut current: Option<PiTranscriptTurn> = None;
    let mut image_seq = 0usize;
    for entry in active {
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" && role != "toolResult" && role != "tool" {
            continue;
        }
        let ts = parse_timestamp(entry.get("timestamp"))
            .or_else(|| {
                message
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
            })
            .unwrap_or_else(Utc::now);
        let mut attachments = Vec::new();
        let text =
            content_text_and_media(message.get("content"), ts, &mut attachments, &mut image_seq);
        if role == "user" {
            if let Some(done) = current.take() {
                if has_turn_content(&done) {
                    turns.push(done);
                }
            }
            if !text.trim().is_empty() || !attachments.is_empty() {
                current = Some(PiTranscriptTurn {
                    user: text,
                    assistant: String::new(),
                    ts,
                    attachments,
                });
            }
        } else if role == "assistant" {
            if !text.trim().is_empty() || !attachments.is_empty() {
                match current.as_mut() {
                    Some(turn) => {
                        if !text.trim().is_empty() {
                            if !turn.assistant.is_empty() {
                                turn.assistant.push_str("\n\n");
                            }
                            turn.assistant.push_str(&text);
                        }
                        turn.attachments.extend(attachments);
                    }
                    None => {
                        current = Some(PiTranscriptTurn {
                            user: String::new(),
                            assistant: text,
                            ts,
                            attachments,
                        });
                    }
                }
            }
        } else if !attachments.is_empty() {
            if let Some(turn) = current.as_mut() {
                turn.attachments.extend(attachments);
            }
        }
    }
    if let Some(done) = current {
        if has_turn_content(&done) {
            turns.push(done);
        }
    }
    turns
}

fn has_turn_content(turn: &PiTranscriptTurn) -> bool {
    !turn.user.trim().is_empty()
        || !turn.assistant.trim().is_empty()
        || !turn.attachments.is_empty()
}

/// Parse one Pi JSONL transcript into the listing metadata. Corrupt lines and
/// non-session files are skipped safely.
/// Lightweight line view for transcript summaries. Unknown fields (the giant
/// `content` arrays, tool payloads, etc.) are skipped by serde without
/// allocating a `Value` tree; only the few summary fields are materialized.
/// The one line that actually needs user text is re-parsed in full below.
#[derive(Deserialize)]
struct PiLineSummary {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    cwd: Option<String>,
    timestamp: Option<Value>,
    name: Option<String>,
    provider: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    message: Option<PiMessageSummary>,
}

#[derive(Deserialize)]
struct PiMessageSummary {
    role: Option<String>,
    timestamp: Option<i64>,
    provider: Option<String>,
    model: Option<String>,
}

pub fn parse_pi_session_file(path: &Path) -> Option<PiSessionFile> {
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let fallback_modified = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(Utc::now);

    let mut header_id: Option<String> = None;
    let mut header_cwd = String::new();
    let mut created: Option<DateTime<Utc>> = None;
    let mut last_activity: Option<DateTime<Utc>> = None;
    let mut session_name: Option<String> = None;
    let mut first_user_message: Option<String> = None;
    let mut turn_count: u64 = 0;
    let mut observed_model: Option<String> = None;

    // Read raw bytes per line: `lines().map_while(Result::ok)` stopped at the
    // first invalid-UTF-8 line (a torn concurrent append), silently ignoring
    // every entry after it. One corrupt line must skip only itself.
    let mut reader = reader;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let Ok(read) = reader.read_until(b'\n', &mut raw) else {
            break;
        };
        if read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<PiLineSummary>(line) else {
            continue;
        };
        let kind = value.kind.as_deref().unwrap_or("");
        if header_id.is_none() {
            if kind != "session" {
                continue;
            }
            header_id = value
                .id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            header_cwd = value.cwd.unwrap_or_default();
            created = parse_timestamp(value.timestamp.as_ref());
            continue;
        }
        if let Some(ts) = parse_timestamp(value.timestamp.as_ref()) {
            last_activity = Some(last_activity.map_or(ts, |prev| prev.max(ts)));
        }
        match kind {
            "session_info" => {
                if let Some(name) = value.name.as_deref() {
                    let trimmed = name.trim();
                    // Pi semantics: the latest entry wins, and an empty name
                    // explicitly clears the session title.
                    session_name = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
            }
            "model_change" => {
                let provider = value.provider.as_deref();
                let model = value.model_id.as_deref();
                if let (Some(provider), Some(model)) = (provider, model) {
                    if !provider.is_empty() && !model.is_empty() {
                        observed_model = Some(format!("{provider}/{model}"));
                    }
                }
            }
            "message" => {
                let Some(message) = value.message.as_ref() else {
                    continue;
                };
                let role = message.role.as_deref().unwrap_or("");
                if let Some(ts) = message
                    .timestamp
                    .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
                {
                    last_activity = Some(last_activity.map_or(ts, |prev| prev.max(ts)));
                }
                if role == "user" {
                    turn_count += 1;
                    if first_user_message.is_none() {
                        // Only the first user turn needs content text; parse
                        // that single line in full instead of every line.
                        if let Ok(full) = serde_json::from_str::<Value>(line) {
                            let text = full
                                .get("message")
                                .and_then(|m| m.get("content"))
                                .map(|content| content_text(Some(content)))
                                .unwrap_or_default();
                            if !text.is_empty() {
                                first_user_message = Some(text);
                            }
                        }
                    }
                } else if role == "assistant" {
                    let provider = message.provider.as_deref();
                    let model = message.model.as_deref();
                    if let (Some(provider), Some(model)) = (provider, model) {
                        if !provider.is_empty() && !model.is_empty() {
                            observed_model = Some(format!("{provider}/{model}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let id = header_id?;
    let created = created.unwrap_or(fallback_modified);
    let last = last_activity.unwrap_or(created).max(created);
    let title = session_name.or_else(|| {
        first_user_message
            .as_deref()
            .and_then(crate::execution::session_meta::truncate_title)
    });
    Some(PiSessionFile {
        path: path.to_path_buf(),
        id,
        cwd: header_cwd,
        created_at: created.to_rfc3339(),
        last_active: last.to_rfc3339(),
        title,
        first_message: first_user_message.unwrap_or_default(),
        turn_count,
        observed_model,
    })
}

fn parse_timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = value?.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|s| !s.is_empty()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn content_text_and_media(
    content: Option<&Value>,
    ts: DateTime<Utc>,
    attachments: &mut Vec<PiTranscriptAttachment>,
    image_seq: &mut usize,
) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            texts.push(text.to_string());
                        }
                    }
                    Some("image") => {
                        if let Some(attachment) = inline_image_attachment(block, ts, image_seq) {
                            attachments.push(attachment);
                        }
                    }
                    Some("toolCall") | Some("tool_use") | Some("toolUse") => {
                        if let Some(attachment) = chat_send_file_attachment(block, ts) {
                            attachments.push(attachment);
                        }
                    }
                    _ => {}
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

fn inline_image_attachment(
    block: &Value,
    ts: DateTime<Utc>,
    image_seq: &mut usize,
) -> Option<PiTranscriptAttachment> {
    let (raw_data, mime) = inline_image_data(block)?;
    let cleaned: String = raw_data
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let bytes = STANDARD
        .decode(&cleaned)
        .or_else(|_| STANDARD_NO_PAD.decode(&cleaned))
        .or_else(|_| URL_SAFE.decode(&cleaned))
        .or_else(|_| URL_SAFE_NO_PAD.decode(&cleaned))
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let ext = image_extension(&mime)?;
    *image_seq += 1;
    Some(PiTranscriptAttachment {
        name: format!("image-{}.{}", *image_seq, ext),
        bytes: Some(bytes),
        source_path: None,
        kind: PiAttachmentKind::Image,
        ts,
    })
}

fn inline_image_data(block: &Value) -> Option<(String, String)> {
    let (data, mime) = if let Some(data) = block.get("data").and_then(Value::as_str) {
        let mime = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .or_else(|| block.get("mediaType"))
            .or_else(|| block.get("media_type"))
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        (data.to_string(), mime.to_string())
    } else {
        let source = block.get("source")?;
        let data = source.get("data").and_then(Value::as_str)?;
        let mime = source
            .get("media_type")
            .or_else(|| source.get("mediaType"))
            .or_else(|| source.get("mime_type"))
            .or_else(|| source.get("mimeType"))
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        (data.to_string(), mime.to_string())
    };
    if let Some(rest) = data.strip_prefix("data:") {
        if let Some((meta, payload)) = rest.split_once(',') {
            let declared = meta.split(';').next().unwrap_or("").trim();
            let mime = if declared.contains('/') {
                declared.to_string()
            } else {
                mime
            };
            return Some((payload.to_string(), mime));
        }
    }
    Some((data, mime))
}

fn image_extension(mime: &str) -> Option<&'static str> {
    let normalized = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match normalized.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        _ => None,
    }
}

fn chat_send_file_attachment(block: &Value, ts: DateTime<Utc>) -> Option<PiTranscriptAttachment> {
    let tool_name = block
        .get("name")
        .or_else(|| block.get("toolName"))
        .or_else(|| block.get("tool_name"))
        .and_then(Value::as_str)?;
    if !tool_name.ends_with("chat_send_file") {
        return None;
    }
    let raw_args = block
        .get("arguments")
        .or_else(|| block.get("args"))
        .or_else(|| block.get("input"))?;
    let args = if let Some(raw) = raw_args.as_str() {
        serde_json::from_str::<Value>(raw).ok()?
    } else {
        raw_args.clone()
    };
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())?;
    let source_path = PathBuf::from(path);
    let name = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file")
        .to_string();
    let kind = match args.get("kind").and_then(Value::as_str) {
        Some("photo") => PiAttachmentKind::Image,
        Some("document") => PiAttachmentKind::File,
        _ => {
            let lower = path.to_ascii_lowercase();
            if [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
                .iter()
                .any(|ext| lower.ends_with(ext))
            {
                PiAttachmentKind::Image
            } else {
                PiAttachmentKind::File
            }
        }
    };
    Some(PiTranscriptAttachment {
        name,
        bytes: None,
        source_path: Some(source_path),
        kind,
        ts,
    })
}

// ── Pi's own session name (`/name` → `session_info` entries) ─────────────────

/// The latest `session_info` name Pi recorded in a transcript — what Pi's own
/// picker / `pi --resume` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSessionName {
    /// Sanitized name; `None` when the entry explicitly CLEARED the title
    /// (Pi writes an empty `name` to clear it).
    pub name: Option<String>,
    /// The entry's own timestamp (RFC3339), when present.
    pub timestamp: Option<String>,
}

/// Append-aware memo for [`latest_pi_session_name`].
///
/// A transcript without any `session_info` entry (the common case for sessions
/// never renamed) makes the backward scan walk the WHOLE file — 50 MB of JSONL
/// per call. `/api/v1/rail` ran that for every controlled session on every
/// poll. Transcripts are append-only, so we remember how far we scanned and
/// only read the appended tail; a shrunken file resets to a full scan.
#[derive(Clone)]
struct NameScanCache {
    len: u64,
    mtime_ns: u128,
    /// Byte offset just past the last complete (newline-terminated) line we
    /// have already folded into `found`.
    next_offset: u64,
    found: Option<PiSessionName>,
}

fn name_scan_cache() -> &'static Mutex<HashMap<PathBuf, NameScanCache>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, NameScanCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_name_scan(path: &Path, entry: NameScanCache) {
    if let Ok(mut cache) = name_scan_cache().lock() {
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), entry);
    }
}

/// Forward scan of `[from, EOF)` collecting the latest `session_info` entry.
/// Returns the new latest entry (or `None` when the chunk had none) and the
/// offset just past the last complete line consumed.
fn scan_session_name_forward(
    file: &mut std::fs::File,
    from: u64,
    previous: Option<PiSessionName>,
) -> Option<(Option<PiSessionName>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: usize = 64 * 1024;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut found = previous;
    let mut consumed_to = from;
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let read = file.read(&mut buf).ok()?;
        if read == 0 {
            break;
        }
        let slice: &[u8] = &buf[..read];
        // Whatever was pending has no newline yet; splice and continue.
        if !pending.is_empty() {
            pending.extend_from_slice(slice);
            let owned = std::mem::take(&mut pending);
            let Some(last_nl) = owned.iter().rposition(|b| *b == b'\n') else {
                pending = owned;
                continue;
            };
            process_session_name_lines(&owned[..last_nl], &mut found);
            consumed_to += (last_nl + 1) as u64;
            // The tail after the last newline stays pending.
            let rest = &owned[last_nl + 1..];
            if !rest.is_empty() {
                pending.extend_from_slice(rest);
            }
            continue;
        }
        let Some(last_nl) = slice.iter().rposition(|b| *b == b'\n') else {
            pending.extend_from_slice(slice);
            continue;
        };
        process_session_name_lines(&slice[..last_nl], &mut found);
        consumed_to += (last_nl + 1) as u64;
        let rest = &slice[last_nl + 1..];
        if !rest.is_empty() {
            pending.extend_from_slice(rest);
        }
    }
    Some((found, consumed_to))
}

fn process_session_name_lines(chunk: &[u8], found: &mut Option<PiSessionName>) {
    for line in chunk.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("session_info") {
            continue;
        }
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .map(|raw| raw.replace(['\r', '\n'], " "))
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty());
        *found = Some(PiSessionName {
            name,
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
}

/// Read the latest `session_info` entry from a Pi transcript. `None` when the
/// transcript has no `session_info` entry at all (Pi never named it).
///
/// Scans backwards in chunks so a multi-megabyte transcript (inline images)
/// costs one tail read on the common path (Pi appends the entry), falling back
/// to earlier chunks only when the entry sits further back. Results are memoed
/// and appended bytes are scanned incrementally.
pub fn latest_pi_session_name(path: &Path) -> Option<PiSessionName> {
    let Some((len, mtime_ns)) = file_stamp(path) else {
        return latest_pi_session_name_uncached(path);
    };
    let cached = name_scan_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(path).cloned());
    if let Some(entry) = &cached {
        if entry.len == len && entry.mtime_ns == mtime_ns {
            return entry.found.clone();
        }
        if len >= entry.next_offset && len >= entry.len {
            let Ok(mut file) = std::fs::File::open(path) else {
                return entry.found.clone();
            };
            if let Some((found, consumed_to)) =
                scan_session_name_forward(&mut file, entry.next_offset, entry.found.clone())
            {
                cache_name_scan(
                    path,
                    NameScanCache {
                        len,
                        mtime_ns,
                        next_offset: consumed_to,
                        found: found.clone(),
                    },
                );
                return found;
            }
        }
    }
    let found = latest_pi_session_name_uncached(path);
    // After a full scan the incremental cursor restarts at the last complete
    // line boundary so an unterminated tail is re-read once it is finished.
    let next_offset = last_complete_line_end(path).unwrap_or(0);
    cache_name_scan(
        path,
        NameScanCache {
            len,
            mtime_ns,
            next_offset,
            found: found.clone(),
        },
    );
    found
}

fn last_complete_line_end(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return Some(0);
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = vec![0u8; 1];
    file.seek(SeekFrom::Start(len - 1)).ok()?;
    file.read_exact(&mut buf).ok()?;
    if buf[0] == b'\n' {
        return Some(len);
    }
    // File ends without a newline: rescan from the end at the next call by
    // pointing at the start of that unterminated line.
    let mut window = 64 * 1024u64;
    loop {
        let start = len.saturating_sub(window);
        let mut chunk = vec![0u8; (len - start) as usize];
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut chunk).ok()?;
        if let Some(pos) = chunk.iter().rposition(|b| *b == b'\n') {
            return Some(start + pos as u64 + 1);
        }
        if start == 0 {
            return Some(0);
        }
        window = window.saturating_mul(2);
    }
}

fn latest_pi_session_name_uncached(path: &Path) -> Option<PiSessionName> {
    use std::io::{Read, Seek, SeekFrom};

    const CHUNK: u64 = 32 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let mut pos = len;
    // The first (possibly partial) line of the chunk we just read is the END
    // of a line whose beginning lives in an earlier chunk; carry it back.
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let start = pos.saturating_sub(CHUNK);
        let mut combined = vec![0u8; (pos - start) as usize];
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut combined).ok()?;
        combined.extend_from_slice(&carry);
        let complete_start = if start == 0 {
            0
        } else {
            match combined.iter().position(|b| *b == b'\n') {
                Some(idx) => idx + 1,
                None => {
                    carry = combined;
                    pos = start;
                    continue;
                }
            }
        };
        for line in combined[complete_start..].split(|b| *b == b'\n').rev() {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if value.get("type").and_then(Value::as_str) != Some("session_info") {
                continue;
            }
            let name = value
                .get("name")
                .and_then(Value::as_str)
                .map(|raw| raw.replace(['\r', '\n'], " "))
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty());
            return Some(PiSessionName {
                name,
                timestamp: value
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        if start == 0 {
            return None;
        }
        carry = combined[..complete_start].to_vec();
        pos = start;
    }
}

/// Append a `session_info` entry to a Pi transcript in Pi's own on-disk shape,
/// so `pi --resume` / Pi's picker reads the same name patele shows. Returns the
/// RFC3339 timestamp written (millisecond precision — what Pi itself writes).
///
/// **Metadata only** (red line: not a prompt): Pi's `session_info` entry never
/// enters the model's conversation, and this is the exact entry Pi's own
/// `setSessionName` / `/name` appends (`type`, `id`, `parentId`, `timestamp`,
/// `name`) — nothing else in the transcript is touched.
pub fn append_pi_session_name(path: &Path, name: &str) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom, Write};

    const TAIL: u64 = 64 * 1024;
    let sanitized = name.replace(['\r', '\n'], " ");
    let sanitized = sanitized.trim();

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Pi transcript is empty (no session header)",
        ));
    }
    // `parentId` is the transcript's current leaf: its last entry's `id`.
    // Read the tail only — the leaf is always at the end of the file.
    let tail_start = len.saturating_sub(TAIL);
    let mut tail = vec![0u8; (len - tail_start) as usize];
    file.seek(SeekFrom::Start(tail_start))?;
    file.read_exact(&mut tail)?;
    let tail_text = String::from_utf8_lossy(&tail);
    let mut parent: Option<String> = None;
    let mut last_line: Option<String> = None;
    for line in tail_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        last_line = Some(trimmed.to_string());
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Some(id) = value
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                parent = Some(id.to_string());
            }
        }
    }
    // Pi's `generateId()` shape: 8 lowercase hex chars, unique in this file.
    let mut id = String::new();
    for _ in 0..100 {
        let mut bytes = [0u8; 4];
        if getrandom::getrandom(&mut bytes).is_err() {
            break;
        }
        let candidate: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        if !tail_text.contains(&format!("\"id\":\"{candidate}\""))
            && !tail_text.contains(&format!("\"id\": \"{candidate}\""))
        {
            id = candidate;
            break;
        }
    }
    if id.is_empty() {
        // Extremely unlikely (100 collisions or a failed RNG); derive a unique
        // fallback from the clock so the tree stays valid.
        id = format!("{:08x}", chrono::Utc::now().timestamp_millis() as u32);
        if last_line.as_deref().is_some_and(|l| l.contains(&id)) {
            id = format!("{:08x}", chrono::Utc::now().timestamp_micros() as u32);
        }
    }
    let timestamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let entry = serde_json::json!({
        "type": "session_info",
        "id": id,
        "parentId": parent,
        "timestamp": timestamp,
        "name": sanitized,
    });
    let needs_newline = tail.last().is_some_and(|b| *b != b'\n');
    if needs_newline {
        file.write_all(b"\n")?;
    }
    file.write_all(serde_json::to_string(&entry)?.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()?;
    file.sync_data()?;
    Ok(timestamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_cwd_like_pi() {
        assert_eq!(
            encode_cwd(Path::new("/Users/you/proj")),
            "--Users-you-proj--"
        );
        assert_eq!(encode_cwd(Path::new("/tmp/a:b/c")), "--tmp-a-b-c--");
    }

    #[test]
    fn parses_header_messages_name_and_model() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("2026-01-01T00-00-00_uuid.jsonl");
        let lines = [
            serde_json::json!({"type":"session","version":3,"id":"uuid-1","timestamp":"2026-01-01T10:00:00Z","cwd":"/work/demo"}),
            serde_json::json!({"type":"model_change","id":"m1","parentId":null,"timestamp":"2026-01-01T10:00:01Z","provider":"anthropic","modelId":"claude-sonnet-4-5"}),
            serde_json::json!({"type":"message","id":"u1","parentId":"m1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"user","content":"fix the login bug"}}),
            serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:03Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"provider":"anthropic","model":"claude-sonnet-4-5"}}),
            serde_json::json!({"type":"session_info","id":"n1","parentId":"a1","timestamp":"2026-01-01T10:00:04Z","name":"Login fix"}),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, body).unwrap();
        let parsed = parse_pi_session_file(&path).unwrap();
        assert_eq!(parsed.id, "uuid-1");
        assert_eq!(parsed.cwd, "/work/demo");
        assert_eq!(parsed.title.as_deref(), Some("Login fix"));
        assert_eq!(parsed.first_message, "fix the login bug");
        assert_eq!(parsed.turn_count, 1);
        assert_eq!(
            parsed.observed_model.as_deref(),
            Some("anthropic/claude-sonnet-4-5")
        );
        assert_eq!(parsed.created_at, "2026-01-01T10:00:00+00:00");
        assert_eq!(parsed.last_active, "2026-01-01T10:00:04+00:00");
    }

    #[test]
    fn reconstructs_user_assistant_text_turns_from_active_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("t.jsonl");
        let lines = [
            serde_json::json!({"type":"session","version":3,"id":"sid","timestamp":"2026-01-01T10:00:00Z","cwd":"/work/demo"}),
            serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T10:00:01Z","message":{"role":"user","content":"first question"}}),
            serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"first answer"}]}}),
            serde_json::json!({"type":"message","id":"t1","parentId":"a1","timestamp":"2026-01-01T10:00:03Z","message":{"role":"toolResult","content":[{"type":"text","text":"tool output"}]}}),
            serde_json::json!({"type":"message","id":"u2","parentId":"t1","timestamp":"2026-01-01T10:00:04Z","message":{"role":"user","content":"second question"}}),
            serde_json::json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-01T10:00:05Z","message":{"role":"assistant","content":[{"type":"text","text":"second answer"}]}}),
        ];
        std::fs::write(
            &path,
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let turns = pi_session_turns(&path);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].user, "first question");
        assert_eq!(turns[0].assistant, "first answer");
        assert_eq!(turns[1].user, "second question");
        assert_eq!(turns[1].assistant, "second answer");
    }

    #[test]
    fn reconstructs_inline_images_and_chat_send_file_attachments() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("media.jsonl");
        let png = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let jpeg = base64::engine::general_purpose::STANDARD.encode(b"jpeg-bytes");
        let lines = [
            serde_json::json!({"type":"session","version":3,"id":"sid","timestamp":"2026-01-01T10:00:00Z","cwd":"/work/demo"}),
            serde_json::json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T10:00:01.123Z","message":{"role":"user","content":[{"type":"text","text":"look"},{"type":"image","data":png,"mimeType":"image/png"}]}}),
            serde_json::json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"assistant","content":[{"type":"toolCall","name":"patele_chat_send_file","arguments":{"path":"/work/out/chart.png","caption":"chart"}},{"type":"text","text":"sent"}]}}),
            serde_json::json!({"type":"message","id":"t1","parentId":"a1","timestamp":"2026-01-01T10:00:03Z","message":{"role":"toolResult","content":[{"type":"text","text":"delivered"},{"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":jpeg}}]}}),
        ];
        std::fs::write(
            &path,
            lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let turns = pi_session_turns(&path);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].user, "look");
        assert_eq!(turns[0].assistant, "sent");
        assert_eq!(turns[0].attachments.len(), 3);
        assert_eq!(turns[0].attachments[0].name, "image-1.png");
        assert_eq!(
            turns[0].attachments[0].bytes.as_deref(),
            Some(&b"png-bytes"[..])
        );
        assert_eq!(turns[0].attachments[1].name, "chart.png");
        assert_eq!(
            turns[0].attachments[1].source_path.as_deref(),
            Some(std::path::Path::new("/work/out/chart.png"))
        );
        assert_eq!(turns[0].attachments[2].name, "image-2.jpg");
        assert_eq!(
            turns[0].attachments[2].bytes.as_deref(),
            Some(&b"jpeg-bytes"[..])
        );
    }

    #[test]
    fn lists_sessions_in_the_cwd_bucket_newest_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let bucket = tmp
            .path()
            .join("sessions")
            .join(encode_cwd(&cwd.canonicalize().unwrap()));
        std::fs::create_dir_all(&bucket).unwrap();
        for (name, id, ts, text) in [
            ("old.jsonl", "old-id", "2026-01-01T10:00:00Z", "old task"),
            ("new.jsonl", "new-id", "2026-01-02T10:00:00Z", "new task"),
        ] {
            let body = [
                serde_json::json!({"type":"session","id":id,"timestamp":ts,"cwd":cwd}),
                serde_json::json!({"type":"message","id":"u1","timestamp":ts,"message":{"role":"user","content":text}}),
            ]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
            std::fs::write(bucket.join(name), body).unwrap();
        }
        let list = list_pi_sessions_in(&tmp.path().join("sessions"), &cwd);
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["new-id", "old-id"]);
        assert_eq!(list[0].title.as_deref(), Some("new task"));
    }

    #[test]
    fn falls_back_to_truncated_first_user_message_for_title() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("s.jsonl");
        let body = [
            serde_json::json!({"type":"session","id":"sid-1","timestamp":"2026-01-01T10:00:00Z","cwd":"/work/demo"}),
            serde_json::json!({"type":"message","id":"u1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"user","content":[{"type":"text","text":"hello   world from pi"}]}}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, body).unwrap();
        let parsed = parse_pi_session_file(&path).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("hello world from pi"));
        assert_eq!(parsed.observed_model, None);
    }

    #[test]
    fn latest_pi_session_name_reads_last_entry_across_chunks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("long.jsonl");
        let big = "x".repeat(100 * 1024);
        let lines = [
            serde_json::json!({"type":"session","id":"sid-1","timestamp":"2026-01-01T10:00:00Z","cwd":"/w"}),
            serde_json::json!({"type":"session_info","id":"n1","parentId":null,"timestamp":"2026-01-01T10:00:01Z","name":"first name"}),
            serde_json::json!({"type":"message","id":"u1","parentId":"n1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"user","content":big}}),
            serde_json::json!({"type":"session_info","id":"n2","parentId":"u1","timestamp":"2026-01-02T10:00:00Z","name":"second name"}),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, body).unwrap();
        let latest = latest_pi_session_name(&path).unwrap();
        assert_eq!(latest.name.as_deref(), Some("second name"));
        assert_eq!(latest.timestamp.as_deref(), Some("2026-01-02T10:00:00Z"));
    }

    #[test]
    fn latest_pi_session_name_falls_back_to_earlier_chunk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("early.jsonl");
        let big = "y".repeat(100 * 1024);
        let lines = [
            serde_json::json!({"type":"session","id":"sid-2","timestamp":"2026-01-01T10:00:00Z","cwd":"/w"}),
            serde_json::json!({"type":"session_info","id":"n1","parentId":null,"timestamp":"2026-01-01T10:00:01Z","name":"early name"}),
            serde_json::json!({"type":"message","id":"u1","parentId":"n1","timestamp":"2026-01-01T10:00:02Z","message":{"role":"user","content":big}}),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, body).unwrap();
        let latest = latest_pi_session_name(&path).unwrap();
        assert_eq!(latest.name.as_deref(), Some("early name"));
        assert_eq!(latest.timestamp.as_deref(), Some("2026-01-01T10:00:01Z"));
    }

    #[test]
    fn latest_pi_session_name_is_none_without_an_entry_or_clears_on_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("none.jsonl");
        std::fs::write(
            &path,
            serde_json::json!({"type":"session","id":"sid-3","timestamp":"2026-01-01T10:00:00Z","cwd":"/w"}).to_string()
                + "\n",
        )
        .unwrap();
        assert!(latest_pi_session_name(&path).is_none());

        let path2 = tmp.path().join("clear.jsonl");
        let body = [
            serde_json::json!({"type":"session","id":"sid-4","timestamp":"2026-01-01T10:00:00Z","cwd":"/w"}),
            serde_json::json!({"type":"session_info","id":"n1","parentId":null,"timestamp":"2026-01-01T10:00:01Z","name":"named"}),
            serde_json::json!({"type":"session_info","id":"n2","parentId":"n1","timestamp":"2026-01-01T10:00:02Z","name":""}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path2, body).unwrap();
        let latest = latest_pi_session_name(&path2).unwrap();
        assert_eq!(
            latest.name, None,
            "an empty name explicitly clears the title"
        );
    }

    #[test]
    fn append_pi_session_name_writes_pis_own_entry_shape() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("s.jsonl");
        // Deliberately no trailing newline: the append must terminate the
        // previous line first.
        let body = [
            serde_json::json!({"type":"session","version":3,"id":"sid-5","timestamp":"2026-01-01T10:00:00.000Z","cwd":"/w"}),
            serde_json::json!({"type":"message","id":"leaf1234","parentId":null,"timestamp":"2026-01-01T10:00:01.000Z","message":{"role":"user","content":"hi"}}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, body).unwrap();

        let stamp = append_pi_session_name(&path, "  my\nnew title \n").unwrap();
        assert!(
            stamp.ends_with('Z') && stamp.contains('.'),
            "stamp: {stamp}"
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        let last = raw.lines().last().unwrap();
        let entry: Value = serde_json::from_str(last).unwrap();
        assert_eq!(entry["type"], "session_info");
        assert_eq!(
            entry["name"], "my new title",
            "newlines collapsed + trimmed"
        );
        assert_eq!(entry["parentId"], "leaf1234", "parent is the current leaf");
        assert_eq!(entry["timestamp"], stamp);
        let id = entry["id"].as_str().unwrap();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        // Every line still parses (the old last line got its newline).
        assert!(raw
            .lines()
            .all(|l| serde_json::from_str::<Value>(l).is_ok()));
        assert_eq!(
            latest_pi_session_name(&path).unwrap().name.as_deref(),
            Some("my new title")
        );
        assert_eq!(
            parse_pi_session_file(&path).unwrap().title.as_deref(),
            Some("my new title")
        );
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cached_parse_reparses_only_when_the_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sess.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session\",\"id\":\"abc\",\"cwd\":\"/x\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n",
        )
        .unwrap();
        let first = parse_pi_session_file_cached(&file).unwrap();
        assert_eq!(first.id, "abc");
        // Same stamp → same cached value even if we tamper with content that
        // leaves (len, mtime) untouched is not possible; verify growth works.
        std::fs::write(
            &file,
            concat!(
                "{\"type\":\"session\",\"id\":\"abc\",\"cwd\":\"/x\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n",
                "{\"type\":\"session_info\",\"name\":\"renamed\",\"timestamp\":\"2026-01-02T00:00:00Z\"}\n"
            ),
        )
        .unwrap();
        let second = parse_pi_session_file_cached(&file).unwrap();
        assert_eq!(second.title.as_deref(), Some("renamed"));
    }

    #[test]
    fn latest_name_reads_appended_entries_incrementally_and_sees_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sess.jsonl");
        std::fs::write(
            &file,
            "{\"type\":\"session\",\"id\":\"abc\",\"cwd\":\"/x\"}\n",
        )
        .unwrap();
        assert_eq!(latest_pi_session_name(&file), None);
        // Append a name entry → the incremental tail scan must see it.
        let mut body = std::fs::read_to_string(&file).unwrap();
        body.push_str("{\"type\":\"session_info\",\"name\":\"first\",\"timestamp\":\"t1\"}\n");
        std::fs::write(&file, &body).unwrap();
        assert_eq!(
            latest_pi_session_name(&file)
                .and_then(|n| n.name)
                .as_deref(),
            Some("first")
        );
        // Append a clearing entry (empty name) → seen too.
        body.push_str("{\"type\":\"session_info\",\"name\":\"\",\"timestamp\":\"t2\"}\n");
        std::fs::write(&file, &body).unwrap();
        let cleared = latest_pi_session_name(&file).expect("entry exists");
        assert_eq!(cleared.name, None);
        assert_eq!(cleared.timestamp.as_deref(), Some("t2"));
    }
    #[test]
    fn find_pi_session_file_by_name_matches_suffix_and_prefers_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let bucket = tmp
            .path()
            .join(encode_cwd(&project.components().collect::<PathBuf>()));
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(
            bucket.join("2026-01-01T00-00-00-000Z_patele-s1.jsonl"),
            "{}\n",
        )
        .unwrap();
        std::fs::write(
            bucket.join("2026-02-01T00-00-00-000Z_patele-s1.jsonl"),
            "{}\n",
        )
        .unwrap();
        std::fs::write(
            bucket.join("2026-03-01T00-00-00-000Z_patele-s10.jsonl"),
            "{}\n",
        )
        .unwrap();
        let found = find_pi_session_file_by_name(tmp.path(), &project, &["patele-s1".to_string()])
            .expect("filename match");
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some("2026-02-01T00-00-00-000Z_patele-s1.jsonl"),
            "suffix match must not confuse s1 with s10, newest wins"
        );
        assert!(find_pi_session_file_by_name(
            tmp.path(),
            &project,
            &["01a2b602-9c3d-75a0-84c3-0664aab52093".to_string()]
        )
        .is_none());
    }
}
