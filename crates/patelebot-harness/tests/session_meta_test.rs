//! v0.8.21 — per-session `meta.json` write/read/list.
//!

use patelebot_harness::{
    list_session_metas, read_session_meta, write_session_meta, AgentVendor, PermissionMode,
    SessionMeta, SessionOrigin, SessionProtocol,
};
use tempfile::TempDir;

fn sample_meta(sid: &str, slug: &str, last_active: &str, uuid: &str) -> SessionMeta {
    SessionMeta {
        model_pinned_generation: None,
        mode: None,
        tool_face: None,
        managed_by: Default::default(),
        stopped_at: None,
        sid: sid.into(),
        slug: slug.into(),
        vendor: AgentVendor::Pi,
        protocol: SessionProtocol::StreamJson,
        role: "cto".into(),
        permission_mode: PermissionMode::Skip,
        owner: "user:web-api".into(),
        vendor_uuid: uuid.into(),
        model: None,
        observed_model: None,
        effort: None,
        host: "local".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        last_active: last_active.into(),
        origin: SessionOrigin::Patelebot,
        title: None,
        title_source: None,
        turn_count: 0,
        cost_usd: None,
        tokens_total: None,
        role_sha: None,
        skills_sha: None,
        trigger: None,
        parent_sid: None,
        spawned_by_role: None,
        delegation_depth: 0,
    }
}

#[test]
fn meta_write_is_atomic_overwrite() {
    // A second write replaces the file in place (tmp + rename), leaving exactly
    // one parseable meta.json — no stale `.tmp` companion is read back.
    let proj = TempDir::new().unwrap();
    write_session_meta(
        proj.path(),
        &sample_meta("s1", "demo", "2026-06-01T00:00:00Z", "u1"),
    )
    .unwrap();
    write_session_meta(
        proj.path(),
        &sample_meta("s1", "demo", "2026-06-29T00:00:00Z", "u1-new"),
    )
    .unwrap();
    let got = read_session_meta(proj.path(), "s1").unwrap();
    assert_eq!(got.vendor_uuid, "u1-new", "second write wins");
    assert_eq!(got.last_active, "2026-06-29T00:00:00Z");
}

#[test]
fn list_session_metas_sorted_by_last_active_desc() {
    let proj = TempDir::new().unwrap();
    write_session_meta(
        proj.path(),
        &sample_meta("s1", "demo", "2026-06-01T00:00:00Z", "u1"),
    )
    .unwrap();
    write_session_meta(
        proj.path(),
        &sample_meta("s2", "demo", "2026-06-29T00:00:00Z", "u2"),
    )
    .unwrap();
    write_session_meta(
        proj.path(),
        &sample_meta("s3", "demo", "2026-06-15T00:00:00Z", "u3"),
    )
    .unwrap();

    let metas = list_session_metas(proj.path());
    assert_eq!(metas.len(), 3);
    assert_eq!(metas[0].sid, "s2", "newest last_active first");
    assert_eq!(metas[1].sid, "s3");
    assert_eq!(metas[2].sid, "s1");
}

#[test]
fn list_session_metas_empty_when_no_chat_dir() {
    let proj = TempDir::new().unwrap();
    assert!(list_session_metas(proj.path()).is_empty());
}
