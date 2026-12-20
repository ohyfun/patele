//! `GET /api/v1/agents/events` — the global SSE feed the session rail's
//! lifecycle refresher subscribes to (ordinary per-session events plus
//! delegation lifecycle transitions). The team graph endpoint was removed with
//! the Team view.

use std::collections::HashSet;
use std::convert::Infallible;

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Extension,
};
use futures::stream::StreamExt;
use patele_im::gateway::GatewayEvent;
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};

use super::sessions_api::{
    gateway_unavailable_event, parse_last_event_id, reconnect_hint, SessionEventsQuery,
    KEEPALIVE_INTERVAL,
};
use crate::auth::Identity;
use crate::state::AppState;

fn visible_project_slugs(app: &AppState, identity: &Identity) -> Vec<String> {
    patele_core::collect_projects(&app.paths)
        .map(|summaries| {
            summaries
                .into_iter()
                .filter(|s| {
                    let path = app.paths.project_dir(&s.state.slug);
                    crate::routes::api_v1::project_visible(app, identity, &s.state, &path)
                })
                .map(|s| s.state.slug)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone)]
struct EventAcl {
    visible: HashSet<String>,
    allow_unattributed: bool,
}

impl EventAcl {
    fn resolve(app: &AppState, identity: &Identity) -> Self {
        Self {
            visible: visible_project_slugs(app, identity).into_iter().collect(),
            allow_unattributed: identity.is_admin,
        }
    }
}

fn event_visible(ev: &GatewayEvent, acl: &EventAcl) -> bool {
    match ev.slug.as_deref() {
        Some(slug) => acl.visible.contains(slug),
        None => acl.allow_unattributed,
    }
}

/// Render one global-ring entry as the SSE frame `useAgentsEvents` consumes:
/// event name `"delegation"` for a delegation lifecycle transition, else the
/// existing per-sid `"progress"` name (reusing
/// [`super::sessions_api::session_event_payload`] for the JSON body — same
/// shape the per-sid stream sends, now carrying `slug`).
fn agents_event(ev: &GatewayEvent, seq: u64) -> Event {
    let event_name = match ev.kind {
        patele_im::gateway::GatewayEventKind::Delegation { .. } => "delegation",
        patele_im::gateway::GatewayEventKind::SessionLifecycle { .. } => "session_lifecycle",
        _ => "progress",
    };
    Event::default()
        .id(seq.to_string())
        .event(event_name)
        .data(super::sessions_api::session_event_payload(ev).to_string())
}

/// `GET /api/v1/agents/events`
///
/// Global SSE for the team view: every session's `Progress`/`Activity`/
/// `Answer` events PLUS every delegation lifecycle transition, across every
/// visible project. Same replay contract as the per-sid stream (`GET
/// /api/v1/sessions/{sid}/events`): a 256-frame ring keyed by
/// `Last-Event-ID` (header or `?last_event_id=` query), 15s keep-alive, a
/// `reconnect_hint` frame on `Lagged`. No-gateway emits one
/// `gateway_unavailable` frame then keep-alives (never 503 — an
/// `EventSource` would retry-loop on that).
#[utoipa::path(
    get,
    path = "/api/v1/agents/events",
    tag = "agents",
    params(
        ("last_event_id" = Option<String>, Query, description = "Reconnect watermark (query fallback for the `Last-Event-ID` header)"),
    ),
    responses(
        (status = 200, description = "SSE stream (text/event-stream). Frames: `event: progress` (answer/progress/activity, `data` per session_event_payload) and `event: delegation` (a delegation lifecycle transition, `data` additionally carries relation/parent_sid/child_sid/title?/reason?).", content_type = "text/event-stream"),
    ),
)]
pub(crate) async fn handle_agents_events(
    State(app): State<AppState>,
    Extension(identity): Extension<Identity>,
    Query(query): Query<SessionEventsQuery>,
    headers: HeaderMap,
) -> Response {
    let last_id = parse_last_event_id(&headers, &query);
    let rx = app.gateway.as_ref().map(|_| app.global_ring.subscribe());
    let visible = EventAcl::resolve(&app, &identity);
    let stream = match rx {
        Some(rx) => {
            let catchup: Vec<Event> = match last_id {
                Some(since) => app
                    .global_ring
                    .replay_since(since)
                    .into_iter()
                    .filter(|entry| event_visible(&entry.event, &visible))
                    .map(|entry| agents_event(&entry.event, entry.seq))
                    .collect(),
                None => Vec::new(),
            };
            let tap_visible = visible.clone();
            futures::stream::iter(catchup.into_iter().map(Ok::<Event, Infallible>))
                .chain(BroadcastStream::new(rx).filter_map(move |item| {
                    let visible = tap_visible.clone();
                    async move {
                        match item {
                            Ok(entry) if event_visible(&entry.event, &visible) => {
                                Some(Ok(agents_event(&entry.event, entry.seq)))
                            }
                            Ok(_) => None,
                            Err(BroadcastStreamRecvError::Lagged(n)) => {
                                Some(Ok(reconnect_hint(&format!("lagged {n} events"))))
                            }
                        }
                    }
                }))
                .left_stream()
        }
        None => futures::stream::iter(vec![Ok::<Event, Infallible>(gateway_unavailable_event())])
            .right_stream(),
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default().interval(KEEPALIVE_INTERVAL))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_visible_admin_keeps_unattributed_but_not_a_tenants_project() {
        let mut ev = GatewayEvent {
            interim: false,
            id: "e".into(),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: String::new(),
            kind: patele_im::gateway::GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: None,
            slug: None,
        };
        // The operator's ACL: its own visible projects + unattributed frames
        // (a HITL prompt carries no slug).
        let admin = EventAcl {
            visible: ["adminproj".to_string()].into_iter().collect(),
            allow_unattributed: true,
        };
        assert!(
            event_visible(&ev, &admin),
            "unattributed frames still shown"
        );
        ev.slug = Some("adminproj".to_string());
        assert!(event_visible(&ev, &admin));
        // Cross-user fix (2026-07-28) — but NOT a tenant's project. The admin used to subscribe
        // unfiltered, so the team view streamed every tenant's live answers.
        ev.slug = Some("tenantproj".to_string());
        assert!(
            !event_visible(&ev, &admin),
            "a tenant's session events must not reach the operator's team view"
        );
    }

    #[test]
    fn event_visible_tenant_fails_closed_on_missing_slug() {
        let ev = GatewayEvent {
            interim: false,
            id: "e".into(),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: String::new(),
            kind: patele_im::gateway::GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: None,
            slug: None,
        };
        let visible = EventAcl {
            visible: ["demo".to_string()].into_iter().collect(),
            allow_unattributed: false,
        };
        assert!(!event_visible(&ev, &visible));
    }

    #[test]
    fn event_visible_tenant_matches_own_slug_only() {
        let mut ev = GatewayEvent {
            interim: false,
            id: "e".into(),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: String::new(),
            kind: patele_im::gateway::GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: None,
            slug: Some("demo".to_string()),
        };
        let visible = EventAcl {
            visible: ["demo".to_string()].into_iter().collect(),
            allow_unattributed: false,
        };
        assert!(event_visible(&ev, &visible));
        ev.slug = Some("other".to_string());
        assert!(!event_visible(&ev, &visible));
    }
}
