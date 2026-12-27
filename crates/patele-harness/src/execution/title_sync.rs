//! Two-way session-title sync between patele's `meta.json` and Pi's own
//! transcript name (`session_info` entries — what `pi`'s `/name` command and
//! `pi --resume` show).
//!
//! Pi keeps a session's display name as an append-only `session_info` entry in
//! the transcript jsonl (`name`, last entry wins, empty `name` clears it). Pi's
//! RPC `set_session_name` and its TUI `/name` both write that entry. patele
//! keeps the same fact in `meta.json` (`title` / `title_source` /
//! `title_updated_at`). Without reconciliation the two copies drift: a rename
//! in the web console never reaches a *stopped* session's transcript, and a
//! `/name` typed in the Pi CLI never reaches the web rail.
//!
//! [`reconcile_pi_title`] resolves one session's title by recency:
//!
//! * Pi's `session_info` entry is newer than `meta.title_updated_at` →
//!   **adopt** it into `meta` (source `User`, so the auto-title cannot
//!   clobber it) and record the entry's timestamp.
//! * patele holds an explicit (`TitleSource::User`) title that Pi lacks or has
//!   older → **append** a `session_info` entry to Pi's transcript, in Pi's own
//!   on-disk shape.
//!
//! Both directions touch only session metadata — never the conversation, never
//! a prompt (red line). A session without a Pi transcript (or a non-Pi vendor)
//! is left untouched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::execution::pi_sessions::{
    append_pi_session_name, find_pi_session_file_by_name, latest_pi_session_name,
    list_pi_sessions_in, pi_sessions_root,
};
use crate::execution::session_meta::{SessionMeta, TitleSource};
use crate::AgentVendor;

/// What [`reconcile_pi_title`] did to the meta it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiTitleSync {
    /// Nothing to do — titles already agree, or there is no Pi transcript.
    Unchanged,
    /// Pi's `session_info` name was newer: `meta` now carries it (caller must
    /// persist `meta.json`).
    AdoptedFromPi,
    /// patele's explicit rename was newer: a `session_info` entry was appended
    /// to Pi's transcript and `meta.title_updated_at` was stamped (caller must
    /// persist `meta.json`).
    PushedToPi,
}

/// Locate the Pi transcript behind a patele session: the `pi-state.json`
/// sidecar written by the Pi adapter first, then a scan of Pi's own session
/// buckets for the session id (`<vendor_uuid>` or `patele-<sid>`).
pub fn resolve_pi_transcript(project_dir: &Path, sid: &str, vendor_uuid: &str) -> Option<PathBuf> {
    resolve_pi_transcript_with(&pi_sessions_root(), project_dir, sid, vendor_uuid)
}

/// [`resolve_pi_transcript`] against an explicit sessions root (testable).
pub fn resolve_pi_transcript_with(
    sessions_root: &Path,
    project_dir: &Path,
    sid: &str,
    vendor_uuid: &str,
) -> Option<PathBuf> {
    let sidecar = project_dir
        .join(".patele")
        .join("chat")
        .join(sid)
        .join("pi-state.json");
    if let Ok(raw) = std::fs::read_to_string(&sidecar) {
        if let Ok(value) = serde_json::from_str::<Value>(&raw) {
            if let Some(file) = value
                .get("sessionFile")
                .or_else(|| value.get("session_file"))
                .and_then(Value::as_str)
            {
                let path = PathBuf::from(file);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    let mut wanted: Vec<String> = Vec::new();
    if !vendor_uuid.is_empty() {
        wanted.push(vendor_uuid.to_string());
    }
    wanted.push(format!("patele-{sid}"));
    // Positive resolve cache: title sync + turn sync + CLI guard all resolve
    // the same sessions on every rail/history poll. Validation is one `stat`
    // (`is_file`), and a vanished file falls through to a fresh lookup.
    let cache_key = (
        sessions_root.to_path_buf(),
        project_dir.to_path_buf(),
        wanted.join("\u{1f}"),
    );
    if let Ok(cache) = resolve_cache().lock() {
        if let Some(path) = cache.get(&cache_key) {
            if path.is_file() {
                return Some(path.clone());
            }
        }
    }
    // Fast path: Pi names transcripts `<timestamp>_<id>.jsonl`. Scanning
    // filenames avoids parsing/statting every transcript in the bucket for
    // each session.
    let found = find_pi_session_file_by_name(sessions_root, project_dir, &wanted).or_else(|| {
        list_pi_sessions_in(sessions_root, project_dir)
            .into_iter()
            .find(|pi| wanted.contains(&pi.id))
            .map(|pi| pi.path)
    });
    if let Some(path) = &found {
        if let Ok(mut cache) = resolve_cache().lock() {
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(cache_key, path.clone());
        }
    }
    found
}

type ResolveKey = (PathBuf, PathBuf, String);
type ResolveCache = Mutex<HashMap<ResolveKey, PathBuf>>;

fn resolve_cache() -> &'static ResolveCache {
    static CACHE: OnceLock<ResolveCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reconcile one patele session's `meta.title` with Pi's own transcript name.
/// Mutates `meta` only when there is a newer fact on either side; the caller
/// persists `meta.json` when the result is not [`PiTitleSync::Unchanged`].
pub fn reconcile_pi_title(project_dir: &Path, meta: &mut SessionMeta) -> PiTitleSync {
    reconcile_pi_title_in(&pi_sessions_root(), project_dir, meta)
}

/// [`reconcile_pi_title`] against an explicit sessions root (testable without
/// environment writes).
pub fn reconcile_pi_title_in(
    sessions_root: &Path,
    project_dir: &Path,
    meta: &mut SessionMeta,
) -> PiTitleSync {
    if !matches!(meta.vendor, AgentVendor::Pi | AgentVendor::PiBolt) {
        return PiTitleSync::Unchanged;
    }
    let Some(file) =
        resolve_pi_transcript_with(sessions_root, project_dir, &meta.sid, &meta.vendor_uuid)
    else {
        return PiTitleSync::Unchanged;
    };
    let recorded = latest_pi_session_name(&file);
    let pi_name = recorded.as_ref().and_then(|entry| entry.name.clone());
    let meta_ts = meta.title_updated_at.as_deref().and_then(parse_ts);
    let pi_ts = recorded
        .as_ref()
        .and_then(|entry| entry.timestamp.as_deref())
        .and_then(parse_ts);
    // A Pi `session_info` entry is always an explicit name write. When the
    // timestamps cannot order the two sides, the explicit Pi entry wins over an
    // un-timestamped patele title (metas written before this sync existed).
    let pi_is_newer = match (recorded.is_some(), pi_ts, meta_ts) {
        (true, Some(p), Some(m)) => p > m,
        (true, _, None) => true,
        _ => false,
    };

    if pi_is_newer {
        let mut changed = false;
        match (pi_name.as_deref(), meta.title.as_deref()) {
            (Some(name), current) if current != Some(name) => {
                meta.title = Some(name.to_string());
                meta.title_source = Some(TitleSource::User);
                changed = true;
            }
            // Pi explicitly cleared the title (empty `name`): mirror the clear.
            (None, Some(_)) => {
                meta.title = None;
                meta.title_source = None;
                changed = true;
            }
            _ => {}
        }
        let stamp = recorded.as_ref().and_then(|entry| entry.timestamp.clone());
        if stamp.is_some() && meta.title_updated_at != stamp {
            meta.title_updated_at = stamp;
            changed = true;
        }
        return if changed {
            PiTitleSync::AdoptedFromPi
        } else {
            PiTitleSync::Unchanged
        };
    }

    // patele holds the newer explicit rename → mirror it into Pi so the Pi
    // picker / `pi --resume` show the same name.
    if meta.title_source == Some(TitleSource::User) {
        let Some(title) = meta.title.clone().filter(|t| !t.trim().is_empty()) else {
            return PiTitleSync::Unchanged;
        };
        if pi_name.as_deref() == Some(title.as_str()) {
            return PiTitleSync::Unchanged;
        }
        return match append_pi_session_name(&file, &title) {
            Ok(stamp) => {
                meta.title_updated_at = Some(stamp);
                PiTitleSync::PushedToPi
            }
            Err(err) => {
                tracing::warn!(
                    path = %file.display(),
                    error = %err,
                    "pi: could not mirror the session title into the Pi transcript",
                );
                PiTitleSync::Unchanged
            }
        };
    }
    PiTitleSync::Unchanged
}

fn parse_ts(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::session_meta::SessionMeta;
    use crate::AgentVendor;
    use std::path::PathBuf;

    fn temp_project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        (tmp, project)
    }

    fn transcript_with(sessions_root: &Path, project: &Path, id: &str, lines: &[Value]) -> PathBuf {
        let dir = sessions_root.join(crate::execution::pi_sessions::encode_cwd(project));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("2026-01-01T00-00-00_{id}.jsonl"));
        let mut body = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": "2026-01-01T00:00:00.000Z",
            "cwd": project.display().to_string(),
        })
        .to_string();
        for line in lines {
            body.push('\n');
            body.push_str(&line.to_string());
        }
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        path
    }

    fn write_sidecar(project: &Path, sid: &str, pi_id: &str, file: &Path) {
        let dir = project.join(".patele").join("chat").join(sid);
        std::fs::create_dir_all(&dir).unwrap();
        let sidecar = serde_json::json!({ "sessionId": pi_id, "sessionFile": file });
        std::fs::write(dir.join("pi-state.json"), sidecar.to_string()).unwrap();
    }

    fn meta(sid: &str, pi_id: &str) -> SessionMeta {
        SessionMeta {
            sid: sid.into(),
            slug: "alpha".into(),
            vendor: AgentVendor::Pi,
            protocol: crate::SessionProtocol::StreamJson,
            role: String::new(),
            permission_mode: crate::PermissionMode::Skip,
            owner: "user:web-api".into(),
            vendor_uuid: pi_id.into(),
            model: None,
            observed_model: None,
            effort: None,
            mode: None,
            model_pinned_generation: None,
            host: "local".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            last_active: "2026-01-01T00:00:00Z".into(),
            origin: crate::SessionOrigin::Patele,
            title: None,
            title_source: None,
            title_updated_at: None,
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            role_sha: None,
            trigger: None,
            parent_sid: None,
            spawned_by_role: None,
            delegation_depth: 0,
            tool_face: None,
            managed_by: Default::default(),
            stopped_at: None,
        }
    }

    #[test]
    fn pi_name_newer_than_meta_is_adopted() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let file = transcript_with(
            &sessions,
            &project,
            "patele-s1",
            &[serde_json::json!({
                "type": "session_info",
                "id": "aaaa1111",
                "parentId": null,
                "timestamp": "2026-01-02T00:00:00.000Z",
                "name": "renamed in pi",
            })],
        );
        write_sidecar(&project, "s1", "patele-s1", &file);
        let mut meta = meta("s1", "patele-s1");
        meta.title = Some("old web title".into());
        meta.title_source = Some(TitleSource::User);
        meta.title_updated_at = Some("2026-01-01T00:00:00Z".into());

        let outcome = reconcile_pi_title_in(&sessions, &project, &mut meta);
        assert_eq!(outcome, PiTitleSync::AdoptedFromPi);
        assert_eq!(meta.title.as_deref(), Some("renamed in pi"));
        assert_eq!(meta.title_source, Some(TitleSource::User));
        assert_eq!(
            meta.title_updated_at.as_deref(),
            Some("2026-01-02T00:00:00.000Z")
        );
        // Idempotent: a second pass has nothing to do.
        assert_eq!(
            reconcile_pi_title_in(&sessions, &project, &mut meta),
            PiTitleSync::Unchanged
        );
    }

    #[test]
    fn patele_rename_is_appended_to_the_pi_transcript() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let file = transcript_with(
            &sessions,
            &project,
            "patele-s2",
            &[serde_json::json!({
                "type": "message",
                "id": "m1",
                "parentId": null,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "message": { "role": "user", "content": "hi" },
            })],
        );
        write_sidecar(&project, "s2", "patele-s2", &file);
        let mut meta = meta("s2", "patele-s2");
        meta.title = Some("web rename".into());
        meta.title_source = Some(TitleSource::User);
        meta.title_updated_at = Some("2026-01-02T00:00:00.000Z".into());

        let outcome = reconcile_pi_title_in(&sessions, &project, &mut meta);
        assert_eq!(outcome, PiTitleSync::PushedToPi);
        let recorded = latest_pi_session_name(&file).expect("appended session_info");
        assert_eq!(recorded.name.as_deref(), Some("web rename"));
        assert_eq!(meta.title_updated_at, recorded.timestamp);
        // Pi's own parser sees the title too.
        let parsed = crate::execution::pi_sessions::parse_pi_session_file(&file).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("web rename"));

        // Second pass: the appended entry carries the stamp metate carries, so
        // nothing more is appended (no duplicate lines).
        let before = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            reconcile_pi_title_in(&sessions, &project, &mut meta),
            PiTitleSync::Unchanged
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn pi_clear_is_mirrored_into_meta() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let file = transcript_with(
            &sessions,
            &project,
            "patele-s3",
            &[serde_json::json!({
                "type": "session_info",
                "id": "bbbb2222",
                "parentId": null,
                "timestamp": "2026-03-01T00:00:00.000Z",
                "name": "",
            })],
        );
        write_sidecar(&project, "s3", "patele-s3", &file);
        let mut meta = meta("s3", "patele-s3");
        meta.title = Some("old".into());
        meta.title_source = Some(TitleSource::User);
        meta.title_updated_at = Some("2026-01-01T00:00:00Z".into());

        assert_eq!(
            reconcile_pi_title_in(&sessions, &project, &mut meta),
            PiTitleSync::AdoptedFromPi
        );
        assert_eq!(meta.title, None);
        assert_eq!(meta.title_source, None);
    }

    #[test]
    fn no_pi_transcript_leaves_meta_alone() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let mut meta = meta("s9", "patele-s9");
        meta.title = Some("web only".into());
        meta.title_source = Some(TitleSource::User);
        assert_eq!(
            reconcile_pi_title_in(&sessions, &project, &mut meta),
            PiTitleSync::Unchanged
        );
        assert_eq!(meta.title.as_deref(), Some("web only"));
    }

    #[test]
    fn auto_title_is_never_pushed_to_pi() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let file = transcript_with(&sessions, &project, "patele-s4", &[]);
        write_sidecar(&project, "s4", "patele-s4", &file);
        let mut meta = meta("s4", "patele-s4");
        meta.title = Some("auto from first message".into());
        meta.title_source = Some(TitleSource::Auto);
        let before = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            reconcile_pi_title_in(&sessions, &project, &mut meta),
            PiTitleSync::Unchanged
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn transcript_is_found_by_session_id_when_the_sidecar_is_gone() {
        let (tmp, project) = temp_project();
        let sessions = tmp.path().join("pi-sessions");
        let file = transcript_with(
            &sessions,
            &project,
            "patele-s7",
            &[serde_json::json!({
                "type": "session_info",
                "id": "cccc3333",
                "parentId": null,
                "timestamp": "2026-01-02T00:00:00.000Z",
                "name": "found by id",
            })],
        );
        assert!(file.is_file());
        let resolved = resolve_pi_transcript_with(&sessions, &project, "s7", "");
        assert_eq!(resolved.as_deref(), Some(file.as_path()));
    }
}
