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

use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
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

/// [`list_pi_sessions`] against an explicit sessions root (testable without
/// touching the process environment).
pub fn list_pi_sessions_in(sessions_root: &Path, cwd: &Path) -> Vec<PiSessionFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    let normalized: PathBuf = cwd.components().collect();
    dirs.push(sessions_root.join(encode_cwd(&normalized)));
    if let Ok(canonical) = cwd.canonicalize() {
        let dir = sessions_root.join(encode_cwd(&canonical));
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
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
            if let Some(session) = parse_pi_session_file(&canonical) {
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
    for line in reader.lines().map_while(Result::ok) {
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

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        if header_id.is_none() {
            if kind != "session" {
                continue;
            }
            header_id = value
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            header_cwd = value
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            created = parse_timestamp(value.get("timestamp"));
            continue;
        }
        if let Some(ts) = parse_timestamp(value.get("timestamp")) {
            last_activity = Some(last_activity.map_or(ts, |prev| prev.max(ts)));
        }
        match kind {
            "session_info" => {
                if let Some(name) = value.get("name").and_then(Value::as_str) {
                    let trimmed = name.trim();
                    session_name = (!trimmed.is_empty())
                        .then(|| trimmed.to_string())
                        .or(session_name);
                }
            }
            "model_change" => {
                let provider = value.get("provider").and_then(Value::as_str);
                let model = value.get("modelId").and_then(Value::as_str);
                if let (Some(provider), Some(model)) = (provider, model) {
                    if !provider.is_empty() && !model.is_empty() {
                        observed_model = Some(format!("{provider}/{model}"));
                    }
                }
            }
            "message" => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                if message.get("timestamp").and_then(Value::as_i64).is_some() {
                    if let Some(ts) = message
                        .get("timestamp")
                        .and_then(Value::as_i64)
                        .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
                    {
                        last_activity = Some(last_activity.map_or(ts, |prev| prev.max(ts)));
                    }
                }
                if role == "user" {
                    turn_count += 1;
                    if first_user_message.is_none() {
                        let text = content_text(message.get("content"));
                        if !text.is_empty() {
                            first_user_message = Some(text);
                        }
                    }
                } else if role == "assistant" {
                    let provider = message.get("provider").and_then(Value::as_str);
                    let model = message.get("model").and_then(Value::as_str);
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
}
