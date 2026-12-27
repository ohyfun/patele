//! Shared application state passed to every axum handler. Wraps the
//! resolved [`PatelePaths`] so handlers don't re-resolve `from_env()`
//! per request (and tests can swap the projects_root root via
//! `PATELE_HOME` / `PATELE_PROJECTS_ROOT` before constructing
//! [`AppState`]).
//!
//! V0.3 M5.2 added a progress-file-watcher `EventBus` field for the (now
//! removed, v0.9.0 W4) `routes::sse`/`harness_sse`; every live event source
//! today is the gateway's own broadcast (`Gateway::subscribe_events`, see
//! `crate::ring`), so this state carries no file-watcher bus anymore.

use std::collections::HashMap;
use std::sync::Arc;

use patele_core::PatelePaths;
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::auth::AuthState;
use crate::chat_protocol::{WebChannelMessage, WebSendMessage};
use crate::pty::PtyRegistry;

#[derive(Clone)]
pub struct AppState {
    pub paths: Arc<PatelePaths>,
    /// Incremental progress-journal aggregate shared with the live gateway.
    pub progress_projection: Arc<patele_im::progress_projection::ProgressProjection>,
    /// V0.3 M5.3 — auth gate state. Cloned per request, so the inner
    /// `Arc<AuthState>` keeps the token allocation shared. When
    /// `enabled = false` (loopback bind, or `--no-auth` opt-out) the
    /// `auth_layer` middleware short-circuits to pass-through.
    pub auth: Arc<AuthState>,
    /// v0.10.5 — what `GET /health` reports about THIS daemon (home,
    /// build, binds, uptime). Starts `unbound` (home + pid are already
    /// real); `serve` replaces it via [`AppState::with_health_identity`]
    /// once the listeners exist and the addresses are facts.
    pub health: Arc<crate::routes::health::HealthIdentity>,
    /// V0.3.2 F56 — refcounted `tmux pipe-pane` registry shared by
    /// all WS PTY subscribers. The first subscriber to a given
    /// `<slug>` (or `<slug>/<sid>`) creates the FIFO + `pipe-pane`;
    /// the last drop tears them down.
    pub pty: PtyRegistry,
    /// Browser chat inbound bridge. `patele-web` owns only the neutral
    /// JSON shape; `patele-cli` translates this into the IM gateway.
    pub chat_inbound: Option<mpsc::Sender<WebChannelMessage>>,
    /// Browser chat outbound fan-out, fed by the CLI bridge.
    pub chat_outbound: broadcast::Sender<WebSendMessage>,
    /// Browser chat outbound backlog for messages emitted while a
    /// matching web socket is disconnected. Bounded by
    /// [`CHAT_BACKLOG_CAP`] (oldest dropped first) — combined with the
    /// connection registry below, entries only accrue while a recipient
    /// has zero live sockets.
    pub chat_backlog: Arc<Mutex<Vec<WebSendMessage>>>,
    /// Per-recipient (`chat_id`) live web-chat socket count. Shared with
    /// the CLI `web_chat_bridge` so the send path can decide whether an
    /// outbound message rides the live broadcast (≥1 socket) or must be
    /// parked in `chat_backlog` (0 sockets). The WS edge bumps this on
    /// connect and decrements on disconnect.
    pub chat_conns: ChatConns,
    /// V0.8.6 W5b — handle to the live IM gateway, shared with the daemon
    /// that owns the session map (the web server runs in the same daemon
    /// process). `Some` when `patele start` runs the gateway alongside web;
    /// the resource-API session endpoints compose
    /// `Gateway::{session_views,create_session_api,submit_to_sid}` through it. `None` for the standalone "internal web"
    /// path (no daemon gateway) — session endpoints then return 503. The
    /// coupling is a direct crate dep (`patele-web -> patele-im`), acyclic
    /// because `patele-im` does not depend on `patele-web`.
    pub gateway: Option<Arc<Mutex<patele_im::gateway::Gateway>>>,
    /// The `(sid, secret)` registry, held DIRECTLY rather than reached through
    /// `gateway`: verifying a managed session's principal must not queue behind
    /// whatever else holds the gateway lock — including a spawn that is at that
    /// very moment waiting for the vendor to finish this call.
    pub session_principals: Option<Arc<patele_im::principals::SessionPrincipals>>,
    /// `Mcp-Session-Id` bindings — one identity per hand-started vendor PROCESS
    /// (see `crate::routes::mcp`). Always present, like the rings below: it is
    /// pure in-memory state the `/mcp` front door owns, and a daemon restart has
    /// already ended every conversation it described. The idle sweep that reaps
    /// it is spawned alongside the gateway in [`Self::with_gateway`], because
    /// closing a node needs one.
    pub native_bindings: Arc<patele_im::native_bindings::NativeBindings>,
    /// v0.8.22 P1 (review §3.1-3) — per-session SSE replay ring + live tap
    /// (see `crate::ring`'s module doc). Always present (even with no
    /// gateway — it just never gets fed), so the SSE handler doesn't need a
    /// separate `Option`. The feeder task is spawned once, alongside the
    /// gateway, in [`Self::with_gateway`].
    pub(crate) session_ring: Arc<crate::ring::SessionEventRing>,
    /// v0.9.0 W4 (F4) — the team view's cross-session replay ring + live tap
    /// (`GET /api/v1/agents/events`, see `crate::ring::GlobalEventRing`'s
    /// module doc). Same always-present / feeder-spawned-once discipline as
    /// `session_ring` above.
    pub(crate) global_ring: Arc<crate::ring::GlobalEventRing>,
    /// v0.9 T4 — MCP HTTP (`POST /mcp`) dispatch pieces. Built into a
    /// [`patele_im::mcp::McpDispatch`] per request via [`Self::mcp_dispatch`].
    /// `sink` / `pending` are `Some` when the daemon composition root hands
    /// them in (`patele start` with IM on); standalone `patele web` leaves
    /// them `None` so stateful tools return MCP `isError` (mirrors session
    /// REST 503 when `gateway` is `None`).
    pub mcp_sink: Option<patele_im::mcp::GatewayEventSink>,
    /// Shared pending-interaction registry for MCP `interaction/ask` /
    /// `permission/ask` (same Arc the gateway + mcp.sock hold).
    pub mcp_pending: Option<patele_im::mcp::PendingRegistry>,
    /// v0.9.0 reverse-connection — live satellite control channels + exec
    /// dial-back rendezvous (`GET /api/v1/hosts/channel` / `…/hosts/exec/{nonce}`
    /// register into this). `patele start` hands in the SAME hub it wires
    /// into the gateway's `HubRemoteHostProxy` ([`Self::with_host_hub`]);
    /// a standalone/default state gets its own (empty) hub — handlers work,
    /// spawns simply find no connected hosts.
    pub host_hub: Arc<patele_harness::HostChannelHub>,
    pub(crate) file_previews: Arc<crate::routes::files::PreviewRegistry>,
    /// Settings → 控制台: the admin/operator chat-style bash console (lazy bash
    /// actor + bounded last-10,000-line history). Always present; the shell
    /// process is started on the first submitted command.
    pub(crate) console: Arc<crate::console::ConsoleManager>,
}

/// Shared map of `chat_id` → live web-chat socket count.
pub type ChatConns = Arc<Mutex<HashMap<String, usize>>>;

/// Hard cap on parked outbound messages. With the connection registry
/// gating inserts, the backlog only fills while a recipient is offline;
/// the cap is a safety valve against an unbounded offline window.
pub const CHAT_BACKLOG_CAP: usize = 1024;

impl AppState {
    /// Resolve paths. Auth defaults to disabled — callers that want a token
    /// gate (the `serve()` non-loopback path) construct via
    /// [`AppState::with_auth`].
    pub fn new(paths: PatelePaths) -> Self {
        Self::build(paths, AuthState::disabled())
    }

    /// Construct an `AppState` with an explicit auth state. Used by
    /// `serve()` once it has decided enabled / token from the bind
    /// heuristic + token-file path.
    pub fn with_auth(paths: PatelePaths, auth: AuthState) -> Self {
        Self::build(paths, auth)
    }

    fn build(paths: PatelePaths, auth: AuthState) -> Self {
        // Boot epoch for SSE replay seqs: each process starts above the highest
        // seq any earlier process emitted, so a tab holding `last_event_id`
        // from before a daemon restart keeps accepting new frames.
        let seq_base = bump_sse_seq_base(&paths);
        let (chat_outbound, _) = broadcast::channel(256);
        let progress_projection =
            patele_im::progress_projection::ProgressProjection::new(paths.clone());
        let health = Arc::new(crate::routes::health::HealthIdentity::unbound(&paths));
        let console = Arc::new(crate::console::ConsoleManager::new(&paths));
        Self {
            paths: Arc::new(paths),
            progress_projection,
            auth: Arc::new(auth),
            health,
            pty: PtyRegistry::new(),
            chat_inbound: None,
            chat_outbound,
            chat_backlog: Arc::new(Mutex::new(Vec::new())),
            chat_conns: Arc::new(Mutex::new(HashMap::new())),
            gateway: None,
            session_principals: None,
            native_bindings: Arc::new(patele_im::native_bindings::NativeBindings::new()),
            session_ring: Arc::new(crate::ring::SessionEventRing::with_seq_base(seq_base)),
            global_ring: Arc::new(crate::ring::GlobalEventRing::with_seq_base(seq_base)),
            mcp_sink: None,
            mcp_pending: None,
            host_hub: Arc::new(patele_harness::HostChannelHub::default()),
            file_previews: Arc::new(crate::routes::files::PreviewRegistry::default()),
            console,
        }
    }

    /// v0.10.5 — publish the bound `/health` identity. Only `serve` calls
    /// it: the addresses are not knowable until after `TcpListener::bind`
    /// (a `:0` bind has no port before then), so reporting them earlier
    /// would mean reporting a request rather than a fact.
    pub fn with_health_identity(mut self, identity: crate::routes::health::HealthIdentity) -> Self {
        self.health = Arc::new(identity);
        self
    }

    /// v0.9.0 reverse-connection — share the daemon's host-channel hub (the
    /// same instance the gateway's `HubRemoteHostProxy` opens execs
    /// through) so satellite WS registrations and spawn-path lookups meet.
    pub fn with_host_hub(mut self, hub: Arc<patele_harness::HostChannelHub>) -> Self {
        self.host_hub = hub;
        self
    }

    pub fn with_chat_bridge(
        mut self,
        inbound: mpsc::Sender<WebChannelMessage>,
        outbound: broadcast::Sender<WebSendMessage>,
        backlog: Arc<Mutex<Vec<WebSendMessage>>>,
        conns: ChatConns,
    ) -> Self {
        self.chat_inbound = Some(inbound);
        self.chat_outbound = outbound;
        self.chat_backlog = backlog;
        self.chat_conns = conns;
        self
    }

    /// V0.8.6 W5b — attach the live IM gateway handle. `patele start`
    /// builds the `Arc<Mutex<Gateway>>` once (composition root) and clones
    /// it into the web state factory here and into the daemon, so both
    /// drive the *same* in-memory session map. The standalone "internal
    /// web" path never calls this, leaving `gateway = None` so session
    /// endpoints return 503.
    ///
    /// v0.8.22 P1 (review §3.1-3) — also spawns the ONE persistent
    /// `crate::ring::spawn_ring_feeder` task for this gateway, so the SSE
    /// replay ring stays populated for as long as the daemon runs,
    /// independent of whether any per-session SSE client is connected. This
    /// is a composition-root call (mirrors the gateway attach itself): call
    /// it more than once and you get one feeder task per call, each
    /// independently recording the same events into the ring under
    /// different seqs — harmless in practice (nothing production does this)
    /// but not something to do casually.
    pub fn with_gateway(
        mut self,
        gateway: Arc<Mutex<patele_im::gateway::Gateway>>,
        principals: Arc<patele_im::principals::SessionPrincipals>,
    ) -> Self {
        if let Ok(guard) = gateway.try_lock() {
            if let Some(projection) = guard.progress_projection() {
                debug_assert!(Arc::ptr_eq(&self.progress_projection, &projection));
                self.progress_projection = projection;
            }
        }
        self.progress_projection.start_hydration();
        self.session_principals = Some(Arc::clone(&principals));
        // v0.10 — reap the `Mcp-Session-Id` bindings of hand-started clients that
        // went away without saying so (most of them: only legacy harness and acp were
        // observed sending `DELETE`). Same one-task-per-`with_gateway` discipline
        // as the feeders below.
        crate::routes::mcp::spawn_binding_reaper(
            Arc::clone(&gateway),
            principals,
            Arc::clone(&self.native_bindings),
        );
        crate::ring::spawn_ring_feeder(Arc::clone(&gateway), Arc::clone(&self.session_ring));
        // v0.9.0 W4 — the team view's global feeder, spawned alongside the
        // per-sid one (same composition-root call, same "one feeder per
        // `with_gateway` call" caveat documented above).
        crate::ring::spawn_global_ring_feeder(Arc::clone(&gateway), Arc::clone(&self.global_ring));
        self.gateway = Some(gateway);
        self
    }

    /// [`Self::with_gateway`] for a caller that still OWNS the gateway — it
    /// takes the principal registry off it before wrapping, so the two can
    /// never be wired from different gateways.
    pub fn with_gateway_owned(self, gateway: patele_im::gateway::Gateway) -> Self {
        let principals = gateway.principals();
        self.with_gateway(Arc::new(Mutex::new(gateway)), principals)
    }

    /// v0.9 T4 — attach the MCP dispatch pieces the daemon composition root
    /// already owns for `mcp.sock`. `patele start` clones the same sink /
    /// pending into web (gateway is attached separately via
    /// [`Self::with_gateway`]) so `POST /mcp` drives the live session map.
    /// Standalone `patele web` never calls this — protocol-core tools
    /// (`status` / `tools/list`) still work; gateway-backed
    /// tools return MCP `isError`.
    pub fn with_mcp(
        mut self,
        sink: Option<patele_im::mcp::GatewayEventSink>,
        pending: Option<patele_im::mcp::PendingRegistry>,
    ) -> Self {
        self.mcp_sink = sink;
        self.mcp_pending = pending;
        self
    }

    /// Build a per-request [`patele_im::mcp::McpDispatch`] from the pieces
    /// stored on this state. Cheap (clones Arcs / Option senders).
    pub fn mcp_dispatch(&self) -> patele_im::mcp::McpDispatch {
        patele_im::mcp::McpDispatch {
            paths: (*self.paths).clone(),
            sink: self.mcp_sink.clone(),
            pending: self.mcp_pending.clone(),
            gateway: self.gateway.clone(),
        }
    }
}

/// Starting `next_seq` for this daemon process's SSE replay rings. Persists a
/// boot counter in `<patele root>/sse-seq-base` and advances it by a wide
/// stride per boot, so a new process's seqs are always above every seq any
/// earlier process handed to a browser (a client keeps `last_event_id` across
/// reconnects and drops frames whose seq is not greater). Best-effort: an
/// unwritable home degrades to a per-process base of 1, never fails boot.
pub(crate) fn bump_sse_seq_base(paths: &PatelePaths) -> u64 {
    const STRIDE: u64 = 100_000_000;
    let file = paths.root.join("sse-seq-base");
    let previous = std::fs::read_to_string(&file)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let base = previous.saturating_add(STRIDE);
    if let Err(err) = std::fs::create_dir_all(&paths.root)
        .map_err(anyhow::Error::from)
        .and_then(|_| patele_harness::atomic_write_durable(&file, base.to_string().as_bytes()))
    {
        tracing::debug!(%err, "web: could not persist SSE seq base");
    }
    base
}
