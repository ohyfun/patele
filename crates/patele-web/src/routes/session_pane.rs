//! Shared `sid -> per-session pane name` resolution.
//!
//! After F1 there are no project-level panes: every session's pane is named
//! per-sid as `patele-chat-{slug}-{sid}`
//! ([`patele_harness::chat_session_name`]). The adapter spawns every
//! tracked pane under exactly that canonical name (see
//! `Gateway::reconcile_chat_sessions` / `tracked_chat_session_names`), so the
//! web terminal (`pty_ws`) and the read-only snapshot (`pane_snapshot`) both
//! resolve `sid` through the live gateway's
//! [`Gateway::session_resolve`](patele_im::gateway::Gateway::session_resolve)
//! into `{role, vendor, project, ...}` and then build the pane name. Both call
//! sites share this module's helper so the two cannot drift apart (before B5
//! `pty_ws` and `pane_snapshot` each fell back to the project-level
//! `state.tmux_session`, which after F1 matches no live pane -> subscribe
//! empty / instant disconnect).
//!
//! Lock discipline: follows the
//! `super::sessions_api::handle_session_history` pattern -- `session_resolve`
//! is synchronous (no `.await`) and clones only scalars, so it runs inside the
//! gateway guard and the guard is dropped immediately; building the pane name
//! is pure string work done outside the lock.
//!
//! No gateway (standalone "internal web", [`AppState::gateway`] = `None`) ->
//! `PaneResolveError::NoGateway` (-> 503), matching the session-resource-API
//! no-gateway contract; sid not in the gateway -> `PaneResolveError::Unknown`
//! (-> 404).

use patele_im::gateway::SessionResolve;

use crate::state::AppState;

/// The two ways a `sid -> pane` resolution fails; callers map these to HTTP
/// status codes as needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneResolveError {
    /// No live gateway (standalone internal-web). No session table to query -> 503.
    NoGateway,
    /// Gateway is present but has no session for this sid -> 404.
    Unknown,
}

/// Build the per-session pane name -- a pure function (no gateway dependency,
/// easy to unit test).
///
/// pi-only: every session pane is named canonically as
/// [`patele_harness::chat_session_name`] (`patele-chat-{slug}-{sid}`),
/// which is exactly the name the adapter spawns tracked panes under. The
/// `vendor` argument is kept for call-site symmetry but is intentionally
/// unused: there is only one agent and therefore one naming scheme, so the
/// pane name no longer depends on the agent.
pub(crate) fn pane_name_for_vendor(_vendor: &str, slug: &str, sid: &str) -> String {
    patele_harness::chat_session_name(slug, sid)
}

/// Resolve `sid` into `(pane_name, SessionResolve)` through the live gateway.
///
/// On success the pane name is the canonical [`chat_session_name`] for the
/// session's own project (not the URL path slug -- the path slug is only an
/// addressing namespace; the gateway's session record is the source of truth,
/// same as the session-resource API).
///
/// The lock is held only briefly during `session_resolve` (synchronous, no
/// `.await`), then dropped.
/// Like [`resolve_session_pane`], but scoped to the addressed project: the URL
/// `{slug}` was the only thing `project_acl_layer` authorized, so a tenant who
/// guessed another tenant's sid (`s1..sN` are sequential) must not reach that
/// session's pane through their own visible slug. A session that belongs to a
/// different project answers `Unknown` (non-disclosing 404).
pub(crate) async fn resolve_session_pane_in(
    app: &AppState,
    slug: &str,
    sid: &str,
) -> Result<(String, SessionResolve), PaneResolveError> {
    let (pane, resolved) = resolve_session_pane(app, sid).await?;
    if resolved.project != slug {
        return Err(PaneResolveError::Unknown);
    }
    Ok((pane, resolved))
}

pub(crate) async fn resolve_session_pane(
    app: &AppState,
    sid: &str,
) -> Result<(String, SessionResolve), PaneResolveError> {
    let Some(gw) = app.gateway.as_ref() else {
        return Err(PaneResolveError::NoGateway);
    };
    // Clone scalars under the lock and drop the guard immediately (same pattern
    // as handle_session_history).
    let resolved = {
        let guard = gw.lock().await;
        guard.session_resolve(sid)
    };
    let Some(resolved) = resolved else {
        return Err(PaneResolveError::Unknown);
    };
    let pane = pane_name_for_vendor(&resolved.vendor, &resolved.project, &resolved.sid);
    Ok((pane, resolved))
}

#[cfg(test)]
mod tests {
    use super::*;

    // pi-only: the pane name is the canonical chat-session name. This is the
    // core of BUG-6 -- after F1 the name must follow the per-sid scheme, never
    // fall back to the project level.
    #[test]
    fn pane_name_uses_chat_prefix() {
        // pi -> patele-chat-{slug}-{sid} (same source as chat_session_name,
        // which is exactly the name the adapter spawns tracked panes under).
        assert_eq!(
            pane_name_for_vendor("pi", "dev-proj", "s2"),
            patele_harness::chat_session_name("dev-proj", "s2"),
        );
        assert_eq!(
            pane_name_for_vendor("pi", "dev-proj", "s2"),
            "patele-chat-dev-proj-s2",
        );
    }

    #[test]
    fn pane_name_ignores_the_vendor_argument() {
        // The vendor argument is unused (pi is the only agent and there is a
        // single naming scheme): any string -- including an empty one -- yields
        // the same canonical chat name. This also covers legacy session rows
        // whose stored vendor string predates the pi-only collapse.
        let expected = patele_harness::chat_session_name("demo", "s5");
        assert_eq!(pane_name_for_vendor("pi", "demo", "s5"), expected);
        assert_eq!(pane_name_for_vendor("", "demo", "s5"), expected);
        assert_eq!(pane_name_for_vendor("anything", "demo", "s5"), expected);
    }
}
