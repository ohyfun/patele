//! Long-lived adapter for Pi's stable `pi --mode rpc` stdio surface.

pub mod bridge;
pub mod protocol;
pub mod role;
pub mod spawn_spec;
pub mod translate;
pub mod transport;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex, Notify, RwLock};

pub use bridge::{bridge_source, KNOWN_MCP_TOOL_NAMES};
use bridge::{materialize_bridge, parse_ready_status};
use protocol::{
    response_data, PiAvailableModels, PiContextUsage, PiEvent, PiExtensionUiRequest, PiModel,
    PiSessionState, PiSessionStats, PiThinkingLevels,
};
use role::resolve_role;
pub use role::{PiRoleDocument, PiRoleReader};
use spawn_spec::{
    build_spawn_spec, deterministic_session_id, spawn_error_message, PiSessionArg, PiSpawnInput,
    PiSpawnSpec,
};
pub use spawn_spec::{
    default_vendor, pi_bin, vendor_available, vendor_bin, vendor_bin_env, vendor_bin_name,
    PI_BIN_ENV, PI_BIN_NAME, PI_BOLT_BIN_ENV, PI_BOLT_BIN_NAME,
};
use translate::PiTurnTranslator;
use transport::{PiTransport, PiTransportEvent};

use crate::execution::fs_atomic::atomic_write_durable;
use crate::execution::mcp_config::SessionMcpEndpoint;
use crate::execution::session_status::{read_status_file, write_status_file};
use crate::{
    AgentSpecBrief, AgentVendor, ChoiceOption, ChoicePrompt, ContextSource, ContextUsage,
    DetachOutcome, Directive, DirectiveOutcome, ExecutionMode, HarnessAdapter, HarnessError,
    SessionTitleTarget, SpawnCtx, ThreadErrorEvent, ThreadEvent, ThreadHandle, ThreadStatus,
    TitleSync, TurnDisposition, TurnId, TurnInput, TurnRouting, TurnSubmission,
};

pub const PI_RPC_ADAPTER_NAME: &str = "pi-rpc";
const MIN_PI_VERSION: (u64, u64, u64) = (0, 83, 0);
/// Budget for the spawn-time feature handshake (`get_state` + model/level
/// probes + bridge-ready). A cold-started Pi can take tens of seconds to
/// answer its first request (model/config load), so this is deliberately
/// longer than the steady-state [`crate::execution::pi_rpc::transport::REQUEST_TIMEOUT`];
/// failing a cold start at 30s turns a slow start into a hard error.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(90);
static PI_TURN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct PiRpcAdapter {
    /// Which Pi-compatible binary this adapter drives (`pi-bolt` or `pi`).
    /// Both speak the same RPC protocol and share one agent dir/session
    /// format; only the executable differs.
    vendor: AgentVendor,
    live: Arc<StdMutex<HashMap<String, Arc<LiveSession>>>>,
    known: Arc<StdMutex<HashMap<String, StartRecipe>>>,
    role_reader: PiRoleReader,
    /// Per-sid start serialization: `lookup → spawn child → insert` is not
    /// atomic, so two concurrent starts (double-click resume racing a gateway
    /// auto-resume) used to spawn two Pi children on one transcript and leak
    /// the first. One async mutex per sid; the map itself is behind a std
    /// mutex held only to clone the Arc.
    start_locks: Arc<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl std::fmt::Debug for PiRpcAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PiRpcAdapter").finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct StartRecipe {
    spec: AgentSpecBrief,
    ctx: SpawnCtx,
}

struct LiveSession {
    identity: String,
    sid: String,
    vendor: AgentVendor,
    project_dir: PathBuf,
    transport: RwLock<Arc<PiTransport>>,
    config: Mutex<LiveConfig>,
    translate: StdMutex<TranslateState>,
    event_tx: broadcast::Sender<ThreadEvent>,
    event_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    restart_lock: Mutex<()>,
    settling: AtomicBool,
    settled: Notify,
    cached_status: StdMutex<ThreadStatus>,
}

#[derive(Debug, Clone)]
struct LiveConfig {
    role: String,
    role_prompt_path: Option<PathBuf>,
    role_prompt_sha: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    session_file: PathBuf,
    pi_version: String,
    ctx: SpawnCtx,
}

#[derive(Default)]
struct TranslateState {
    translator: PiTurnTranslator,
    completion: Option<Arc<CompletionGate>>,
}

struct CompletionGate {
    reservations: AtomicUsize,
    sealed: AtomicBool,
    drained: Notify,
}

struct CompletionPermit {
    gate: Arc<CompletionGate>,
}

impl CompletionGate {
    fn new_reserved() -> (Arc<Self>, CompletionPermit) {
        let gate = Arc::new(Self {
            reservations: AtomicUsize::new(1),
            sealed: AtomicBool::new(false),
            drained: Notify::new(),
        });
        let permit = CompletionPermit {
            gate: Arc::clone(&gate),
        };
        (gate, permit)
    }

    fn reserve(self: &Arc<Self>) -> Option<CompletionPermit> {
        if self.sealed.load(Ordering::Acquire) {
            return None;
        }
        self.reservations.fetch_add(1, Ordering::AcqRel);
        if self.sealed.load(Ordering::Acquire) {
            self.release();
            return None;
        }
        Some(CompletionPermit {
            gate: Arc::clone(self),
        })
    }

    fn seal(&self) {
        self.sealed.store(true, Ordering::Release);
        if self.reservations.load(Ordering::Acquire) == 0 {
            self.drained.notify_waiters();
        }
    }

    fn release(&self) {
        if self.reservations.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }

    async fn wait_drained(&self) {
        loop {
            let notified = self.drained.notified();
            if self.reservations.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for CompletionPermit {
    fn drop(&mut self) {
        self.gate.release();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiStateSidecar {
    // Accept the snake_case spelling written by an earlier adopted-sidecar
    // version; new writes always serialize camelCase.
    #[serde(alias = "session_id")]
    session_id: String,
    #[serde(alias = "session_file")]
    session_file: PathBuf,
    #[serde(alias = "pi_version")]
    pi_version: String,
    #[serde(
        default,
        alias = "role_prompt_sha",
        skip_serializing_if = "Option::is_none"
    )]
    role_prompt_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default)]
    role: String,
}

struct ReadyTransport {
    transport: Arc<PiTransport>,
    events: broadcast::Receiver<PiTransportEvent>,
    state: PiSessionState,
    models: PiAvailableModels,
    version: String,
}

/// Provenance string recorded in `~/.patele/model-catalog.json` for every
/// capture of Pi's own `get_available_models` answer (spawn handshake and the
/// settings "reload" probe alike).
pub const PI_MODELS_SOURCE: &str = "Pi RPC get_available_models";

/// Map a Pi `get_available_models` answer onto catalog rows (canonical
/// `provider/id`, display label, per-model effort ladder). One mapper for the
/// spawn handshake and the reload probe so the two can never disagree.
fn catalog_models(models: &PiAvailableModels) -> Vec<crate::model_catalog::CatalogModel> {
    models
        .models
        .iter()
        .map(|model| crate::model_catalog::CatalogModel {
            id: model.canonical_id(),
            display_name: (!model.name.trim().is_empty()).then(|| model.name.clone()),
            efforts: model.supported_efforts(),
        })
        .collect()
}

impl PiRpcAdapter {
    pub fn new(vendor: AgentVendor, role_reader: PiRoleReader) -> Self {
        Self {
            vendor,
            live: Arc::new(StdMutex::new(HashMap::new())),
            known: Arc::new(StdMutex::new(HashMap::new())),
            role_reader,
            start_locks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn start_lock_for(&self, sid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.start_locks.lock().unwrap();
        if guard.len() > 512 && !guard.contains_key(sid) {
            guard.clear();
        }
        Arc::clone(
            guard
                .entry(sid.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn lookup(&self, identity: &str) -> Option<Arc<LiveSession>> {
        self.live.lock().unwrap().get(identity).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_ready(
        &self,
        spec: PiSpawnSpec,
        expected_identity: &str,
        sid: &str,
        project_dir: &Path,
        expected_session_file: Option<&Path>,
        expected_model: Option<&str>,
        expected_effort: Option<&str>,
    ) -> Result<ReadyTransport, HarnessError> {
        let version = probe_version(&spec.bin).await?;
        let transport = PiTransport::connect_stdio(&spec)
            .await
            .map_err(HarnessError::SpawnFailed)?;
        // One sid, one body: record the child before the handshake so a
        // daemon restart finds it instead of spawning a second one.
        if let Err(err) = crate::execution::session_body::record(
            project_dir,
            sid,
            transport.pid().await,
            PI_RPC_ADAPTER_NAME,
        ) {
            tracing::warn!(
                %sid,
                error = %err,
                "pi-rpc: body record write failed; a daemon restart cannot see this body"
            );
        }
        transport.set_body_record(project_dir, sid);
        let mut events = transport.take_startup_events();
        let handshake = async {
            let state_fut =
                transport.request_with_timeout(json!({"type":"get_state"}), HANDSHAKE_TIMEOUT);
            let models_fut = transport
                .request_with_timeout(json!({"type":"get_available_models"}), HANDSHAKE_TIMEOUT);
            let levels_fut = transport.request_with_timeout(
                json!({"type":"get_available_thinking_levels"}),
                HANDSHAKE_TIMEOUT,
            );
            let (state, models, levels) = tokio::join!(state_fut, models_fut, levels_fut);
            let state: PiSessionState = response_data(state?)?;
            let models: PiAvailableModels = response_data(models?)?;
            let levels: PiThinkingLevels = response_data(levels?)?;
            if models
                .models
                .iter()
                .any(|model| model.id.is_empty() || model.provider.is_empty())
            {
                return Err("Pi model feature probe returned an invalid model".to_string());
            }
            if levels.levels.is_empty() {
                return Err("Pi thinking-level feature probe returned no levels".to_string());
            }
            Ok::<_, String>((state, models))
        };
        let ready_gate = wait_for_bridge_ready(Arc::clone(&transport), &mut events);
        let (state, models) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let (handshake, _) = tokio::try_join!(handshake, ready_gate)?;
            Ok::<_, String>(handshake)
        })
        .await
        {
            Ok(Ok(state)) => state,
            Ok(Err(error)) => {
                let stderr = transport.stderr_tail();
                let _ = transport.close().await;
                // The inner error already says WHAT failed (a request timeout,
                // an invalid model probe, an empty thinking-level probe, …), so
                // do not blanket it with "requires Pi >= 0.83.0" — that hint is
                // only true for a version probe and actively misleads for the
                // common slow-start timeout. A timeout hint goes here instead.
                let hint = if error.contains("timed out") {
                    "（pi 可能首次启动较慢，稍后重试即可）"
                } else {
                    ""
                };
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi RPC 握手失败: {error}{hint}; stderr: {stderr}"
                )));
            }
            Err(_) => {
                let stderr = transport.stderr_tail();
                let _ = transport.close().await;
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi RPC 握手超时（{}s，pi 可能启动较慢或卡住）; stderr: {stderr}",
                    HANDSHAKE_TIMEOUT.as_secs()
                )));
            }
        };
        if state.session_id != expected_identity {
            let _ = transport.close().await;
            return Err(HarnessError::SpawnFailed(format!(
                "Pi session identity mismatch: expected `{expected_identity}`, got `{}`",
                state.session_id
            )));
        }
        if let Some(expected) = expected_session_file {
            let actual = state.session_file.as_deref().map(Path::new);
            if actual != Some(expected) {
                let _ = transport.close().await;
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi resume file mismatch: expected `{}`, got `{}`",
                    expected.display(),
                    actual
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "none".to_string())
                )));
            }
        }
        if let Some(expected) = expected_model {
            let actual = state.model.as_ref().map(PiModel::canonical_id);
            if actual.as_deref() != Some(expected) {
                let _ = transport.close().await;
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi rejected or changed explicit model `{expected}` (effective `{}`)",
                    actual.as_deref().unwrap_or("none")
                )));
            }
        }
        if let Some(expected) = expected_effort {
            if state.thinking_level != expected {
                let _ = transport.close().await;
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi rejected or clamped explicit effort `{expected}` (effective `{}`)",
                    state.thinking_level
                )));
            }
        }
        Ok(ReadyTransport {
            transport,
            events,
            state,
            models,
            version,
        })
    }

    fn spawn_event_pump(live: Arc<LiveSession>, mut input: broadcast::Receiver<PiTransportEvent>) {
        let live_for_task = Arc::clone(&live);
        let task = tokio::spawn(async move {
            let transport = live_for_task.transport.read().await.clone();
            // Streaming text deltas arrive one record per token. Coalesce them
            // into ~50ms / 4 KiB chunks before publishing on `event_tx`, so a
            // fast model can never overflow the adapter broadcast channel (a
            // lag there surfaces as a fatal "lagged" protocol error) and the
            // gateway/SSE see smooth frames instead of one per token.
            const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
            const DELTA_FLUSH_BYTES: usize = 4096;
            let mut pending_delta = String::new();
            let mut flush_at: Option<tokio::time::Instant> = None;
            loop {
                let received = match flush_at {
                    None => Some(input.recv().await),
                    Some(deadline) => tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline) => None,
                        record = input.recv() => Some(record),
                    },
                };
                let Some(received) = received else {
                    flush_pending_delta(&live_for_task, &mut pending_delta, &mut flush_at);
                    continue;
                };
                let output = match received {
                    Ok(PiTransportEvent::Event(PiEvent::ExtensionUiRequest(request))) => {
                        if let Err(error) =
                            resolve_ui_request(Arc::clone(&transport), request).await
                        {
                            tracing::warn!(sid = %live_for_task.sid, %error, "Pi extension UI resolution failed");
                        }
                        continue;
                    }
                    Ok(PiTransportEvent::Event(PiEvent::ExtensionError { event, error })) => {
                        let _ = live_for_task
                            .event_tx
                            .send(ThreadEvent::Error(ThreadErrorEvent {
                                kind: "protocol".to_string(),
                                message: format!("Pi extension `{event}` failed: {error}"),
                            }));
                        continue;
                    }
                    Ok(PiTransportEvent::Event(event)) => live_for_task
                        .translate
                        .lock()
                        .unwrap()
                        .translator
                        .ingest(event),
                    Ok(PiTransportEvent::Error(message)) => {
                        let mut state = live_for_task.translate.lock().unwrap();
                        let output = state.translator.transport_failed(message.clone());
                        if output.events.is_empty() {
                            let _ =
                                live_for_task
                                    .event_tx
                                    .send(ThreadEvent::Error(ThreadErrorEvent {
                                        kind: "protocol".to_string(),
                                        message,
                                    }));
                            return;
                        }
                        output
                    }
                    Err(broadcast::error::RecvError::Lagged(count)) => {
                        // Display-only deltas may be lost; the authoritative
                        // MessageEnd still arrives later. Never take the active
                        // turn on lag — that dropped the real answer.
                        tracing::warn!(
                            sid = %live_for_task.sid,
                            skipped = count,
                            "Pi RPC event subscriber lagged; dropping missed display records"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                // Pure streaming-delta output: hold it in the coalescing buffer.
                let only_deltas = !output.settled
                    && !output.events.is_empty()
                    && output.events.iter().all(|event| match event {
                        ThreadEvent::ItemUpdated { item } => {
                            matches!(item.details, crate::ThreadItemDetails::AgentMessage(_))
                        }
                        _ => false,
                    });
                if only_deltas {
                    for event in output.events {
                        if let ThreadEvent::ItemUpdated { item } = event {
                            if let crate::ThreadItemDetails::AgentMessage(delta) = item.details {
                                pending_delta.push_str(&delta);
                                if pending_delta.len() >= DELTA_FLUSH_BYTES {
                                    flush_pending_delta(
                                        &live_for_task,
                                        &mut pending_delta,
                                        &mut flush_at,
                                    );
                                } else if flush_at.is_none() {
                                    flush_at =
                                        Some(tokio::time::Instant::now() + DELTA_FLUSH_INTERVAL);
                                }
                            }
                        }
                    }
                    // Do NOT return on `!alive`: the reader broadcasts a queued
                    // `Error` record before the channel closes, and that record is
                    // the only thing that emits `TurnFailed`. Keep draining.
                    continue;
                }
                // Any other output (answer/turn boundary/failure) flushes the
                // held delta text first so stream order is preserved.
                flush_pending_delta(&live_for_task, &mut pending_delta, &mut flush_at);
                let gate = if output.settled {
                    live_for_task.settling.store(true, Ordering::Release);
                    let gate = live_for_task.translate.lock().unwrap().completion.take();
                    if let Some(gate) = &gate {
                        gate.seal();
                    }
                    gate
                } else {
                    None
                };
                if let Some(gate) = gate {
                    gate.wait_drained().await;
                }
                for event in output.events {
                    let terminal = matches!(
                        event,
                        ThreadEvent::TurnCompleted { .. } | ThreadEvent::TurnFailed { .. }
                    );
                    let _ = live_for_task.event_tx.send(event);
                    if terminal {
                        let status = live_for_task.cached_status.lock().unwrap().clone();
                        write_status_file(&live_for_task.project_dir, &live_for_task.sid, &status);
                    }
                }
                if output.settled {
                    live_for_task.settling.store(false, Ordering::Release);
                    live_for_task.settled.notify_waiters();
                }
            }
        });
        *live.event_task.lock().unwrap() = Some(task);
    }

    async fn wait_not_settling(live: &LiveSession) {
        loop {
            let notified = live.settled.notified();
            if !live.settling.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Pi's tool surface is `ManagedSessionBridge`: the patele-owned extension
    /// IS the MCP client, and it hard-fails on load without an endpoint. So
    /// resolve it BEFORE spawning and refuse here with an actionable message —
    /// otherwise the missing endpoint surfaces as a dead child wrapped in
    /// "Pi RPC feature handshake failed", which reads like a version problem.
    fn session_mcp_endpoint(ctx: &SpawnCtx) -> Result<SessionMcpEndpoint, HarnessError> {
        SessionMcpEndpoint::resolve(&ctx.sid, &ctx.secret).ok_or_else(|| {
            HarnessError::SpawnFailed(format!(
                "Pi sessions need a patele MCP principal (sid + per-session secret); \
                 sid=`{}` has none, so the patele bridge extension cannot authenticate",
                ctx.sid
            ))
        })
    }

    async fn start_impl(
        &self,
        spec: &AgentSpecBrief,
        ctx: &SpawnCtx,
    ) -> Result<ThreadHandle, HarnessError> {
        if ctx.remote.is_some() {
            return Err(HarnessError::NotImplemented {
                reason: "remote execution is not yet supported for Pi RPC".to_string(),
            });
        }
        let nominal_identity = deterministic_session_id(&ctx.sid);
        let sidecar_path = pi_state_path(&ctx.project_dir, &ctx.sid);
        let sidecar = read_sidecar(&sidecar_path)?;
        // A session adopted from a pre-existing Pi transcript keeps that
        // transcript's own header id (`--session <file>` preserves it), so its
        // sidecar carries the foreign id. Treat that as the live identity and
        // handshake expectation instead of demanding the nominal
        // `patele-<sid>` id, which Pi only honors on fresh `--session-id` spawns.
        let adopted_foreign_id = sidecar.as_ref().and_then(|state| {
            (state.session_id != nominal_identity && state.session_file.exists())
                .then(|| state.session_id.clone())
        });
        let identity = adopted_foreign_id.unwrap_or_else(|| nominal_identity.clone());
        if let Some(live) = self.lookup(&identity) {
            if live.transport.read().await.is_alive() {
                return Ok(thread_handle(&live, sidecar_path.clone()));
            }
        }
        if let Some(sidecar) = &sidecar {
            if sidecar.session_id != identity {
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi sidecar identity mismatch: expected `{identity}`, got `{}`",
                    sidecar.session_id
                )));
            }
        }
        let role = resolve_role(&self.role_reader, &ctx.project_dir, &ctx.sid, &spec.role)?;
        let model = ctx
            .model_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| sidecar.as_ref().and_then(|state| state.model.clone()))
            .or_else(|| role.model.clone());
        let effort = ctx
            .effort
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| sidecar.as_ref().and_then(|state| state.effort.clone()))
            .or_else(|| role.effort.clone());
        if model.as_deref().is_some_and(|value| !value.contains('/')) {
            return Err(HarnessError::SpawnFailed(
                "Pi model must be canonical provider/model".to_string(),
            ));
        }
        let session = match sidecar.as_ref() {
            Some(state) if state.session_file.exists() => PiSessionArg::Resume {
                session_file: state.session_file.clone(),
            },
            Some(state) if turns_have_history(&ctx.project_dir, &ctx.sid) => {
                return Err(HarnessError::SpawnFailed(format!(
                    "Pi native session missing: {}",
                    state.session_file.display()
                )))
            }
            _ => PiSessionArg::Fresh {
                session_id: identity.clone(),
            },
        };
        let expected_session_file = match &session {
            PiSessionArg::Resume { session_file } => Some(session_file.clone()),
            PiSessionArg::Fresh { .. } => None,
        };
        let spawn = build_spawn_spec(
            self.vendor,
            ctx,
            PiSpawnInput {
                session,
                bridge_extension: materialize_bridge()?,
                mcp: Self::session_mcp_endpoint(ctx)?,
                system_prompt: role.prompt_path.clone(),
                model: model.clone(),
                effort: effort.clone(),
            },
        );
        let ready = self
            .spawn_ready(
                spawn,
                &identity,
                &ctx.sid,
                &ctx.project_dir,
                expected_session_file.as_deref(),
                model.as_deref(),
                effort.as_deref(),
            )
            .await?;
        crate::model_catalog::record_vendor_models_best_effort(
            self.vendor.wire_name(),
            PI_MODELS_SOURCE,
            catalog_models(&ready.models),
        );
        let session_file = ready
            .state
            .session_file
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                HarnessError::SpawnFailed("Pi get_state returned no absolute sessionFile".into())
            })?;
        let effective_model = ready.state.model.as_ref().map(PiModel::canonical_id);
        // Fresh session, nothing requested (no pick, sidecar or role model):
        // what Pi chose is its own default.
        if model.is_none() && expected_session_file.is_none() {
            crate::model_catalog::record_vendor_default_model_best_effort(
                self.vendor.wire_name(),
                effective_model.as_deref(),
            );
        }
        let effective_effort = Some(ready.state.thinking_level.clone());
        let config = LiveConfig {
            role: role.role.clone(),
            role_prompt_path: role.prompt_path.clone(),
            role_prompt_sha: role.prompt_sha.clone(),
            model: effective_model.clone(),
            effort: effective_effort.clone(),
            session_file: session_file.clone(),
            pi_version: ready.version.clone(),
            ctx: ctx.clone(),
        };
        write_sidecar(&sidecar_path, &identity, &config)?;
        let status = ThreadStatus {
            model: effective_model,
            effort: effective_effort,
            context: None,
            goal: None,
            stop_hook_blocks: None,
            // Seeded once at spawn; the event task clones this cached status,
            // so every persisted observation carries the stamp.
            generation: ctx.generation_stamp(),
        };
        let (event_tx, _) = broadcast::channel(1024);
        let live = Arc::new(LiveSession {
            identity: identity.clone(),
            sid: ctx.sid.clone(),
            vendor: self.vendor,
            project_dir: ctx.project_dir.clone(),
            transport: RwLock::new(ready.transport),
            config: Mutex::new(config),
            translate: StdMutex::new(TranslateState::default()),
            event_tx,
            event_task: StdMutex::new(None),
            restart_lock: Mutex::new(()),
            settling: AtomicBool::new(false),
            settled: Notify::new(),
            cached_status: StdMutex::new(status),
        });
        Self::spawn_event_pump(Arc::clone(&live), ready.events);
        self.live
            .lock()
            .unwrap()
            .insert(identity.clone(), Arc::clone(&live));
        self.known.lock().unwrap().insert(
            identity,
            StartRecipe {
                spec: spec.clone(),
                ctx: ctx.clone(),
            },
        );
        Ok(thread_handle(&live, sidecar_path))
    }

    async fn restart_role(
        &self,
        live: Arc<LiveSession>,
        role_name: &str,
    ) -> Result<(), HarnessError> {
        let _restart = live.restart_lock.lock().await;
        Self::wait_not_settling(&live).await;
        if live
            .translate
            .lock()
            .unwrap()
            .translator
            .active_turn_id()
            .is_some()
        {
            return Err(HarnessError::SubmitFailed(
                "Pi role cannot change while a turn is active; retry when settled".into(),
            ));
        }
        let mut config = live.config.lock().await;
        let new_role = resolve_role(&self.role_reader, &live.project_dir, &live.sid, role_name)?;
        if !config.session_file.exists() {
            return Err(HarnessError::SpawnFailed(format!(
                "Pi native session missing: {}",
                config.session_file.display()
            )));
        }
        let old = config.clone();
        if let Some(task) = live.event_task.lock().unwrap().take() {
            task.abort();
        }
        let old_transport = live.transport.read().await.clone();
        old_transport
            .close()
            .await
            .map_err(HarnessError::ShutdownFailed)?;

        let candidate_spec = build_spawn_spec(
            self.vendor,
            &config.ctx,
            PiSpawnInput {
                session: PiSessionArg::Resume {
                    session_file: config.session_file.clone(),
                },
                bridge_extension: materialize_bridge()?,
                mcp: Self::session_mcp_endpoint(&config.ctx)?,
                system_prompt: new_role.prompt_path.clone(),
                model: config.model.clone(),
                effort: config.effort.clone(),
            },
        );
        match self
            .spawn_ready(
                candidate_spec,
                &live.identity,
                &live.sid,
                &live.project_dir,
                Some(&config.session_file),
                config.model.as_deref(),
                config.effort.as_deref(),
            )
            .await
        {
            Ok(ready) => {
                let ready_events = ready.events;
                *live.transport.write().await = ready.transport;
                config.role = new_role.role;
                config.role_prompt_path = new_role.prompt_path;
                config.role_prompt_sha = new_role.prompt_sha;
                config.pi_version = ready.version;
                if let Err(error) = write_sidecar(
                    &pi_state_path(&live.project_dir, &live.sid),
                    &live.identity,
                    &config,
                ) {
                    // The new child is already installed: a sidecar write
                    // failure must not skip spawning its event pump (that would
                    // leave a live, mute session).
                    tracing::warn!(
                        sid = %live.sid,
                        %error,
                        "Pi restart_role: sidecar write failed; continuing with the new child"
                    );
                }
                drop(config);
                Self::spawn_event_pump(Arc::clone(&live), ready_events);
                Ok(())
            }
            Err(candidate_error) => {
                let rollback_spec = build_spawn_spec(
                    self.vendor,
                    &old.ctx,
                    PiSpawnInput {
                        session: PiSessionArg::Resume {
                            session_file: old.session_file.clone(),
                        },
                        bridge_extension: materialize_bridge()?,
                        mcp: Self::session_mcp_endpoint(&old.ctx)?,
                        system_prompt: old.role_prompt_path.clone(),
                        model: old.model.clone(),
                        effort: old.effort.clone(),
                    },
                );
                match self
                    .spawn_ready(
                        rollback_spec,
                        &live.identity,
                        &live.sid,
                        &live.project_dir,
                        Some(&old.session_file),
                        old.model.as_deref(),
                        old.effort.as_deref(),
                    )
                    .await
                {
                    Ok(rollback) => {
                        let rollback_events = rollback.events;
                        *live.transport.write().await = rollback.transport;
                        *config = old;
                        drop(config);
                        Self::spawn_event_pump(Arc::clone(&live), rollback_events);
                        Err(HarnessError::SpawnFailed(format!(
                            "Pi role restart failed and previous role was restored: {candidate_error}"
                        )))
                    }
                    Err(rollback_error) => Err(HarnessError::ThreadDied(format!(
                        "Pi role restart failed ({candidate_error}); rollback also failed ({rollback_error})"
                    ))),
                }
            }
        }
    }

    async fn apply_model(&self, live: &Arc<LiveSession>, model: &str) -> Result<(), HarnessError> {
        let (provider, model_id) = model.split_once('/').ok_or_else(|| {
            HarnessError::SubmitFailed("Pi model must be canonical provider/model".into())
        })?;
        let transport = live.transport.read().await.clone();
        response_data::<PiModel>(
            transport
                .request(json!({"type":"set_model", "provider":provider, "modelId":model_id}))
                .await
                .map_err(HarnessError::SubmitFailed)?,
        )
        .map_err(HarnessError::SubmitFailed)?;
        let state: PiSessionState = response_data(
            transport
                .request(json!({"type":"get_state"}))
                .await
                .map_err(HarnessError::SubmitFailed)?,
        )
        .map_err(HarnessError::SubmitFailed)?;
        let actual = state.model.as_ref().map(PiModel::canonical_id);
        if actual.as_deref() != Some(model) {
            return Err(HarnessError::SubmitFailed(format!(
                "Pi rejected or changed model `{model}` (effective `{}`)",
                actual.as_deref().unwrap_or("none")
            )));
        }
        let mut config = live.config.lock().await;
        config.model = actual.clone();
        write_sidecar(
            &pi_state_path(&live.project_dir, &live.sid),
            &live.identity,
            &config,
        )?;
        live.cached_status.lock().unwrap().model = actual;
        Ok(())
    }

    async fn apply_effort(
        &self,
        live: &Arc<LiveSession>,
        effort: &str,
    ) -> Result<(), HarnessError> {
        let transport = live.transport.read().await.clone();
        let levels: PiThinkingLevels = response_data(
            transport
                .request(json!({"type":"get_available_thinking_levels"}))
                .await
                .map_err(HarnessError::SubmitFailed)?,
        )
        .map_err(HarnessError::SubmitFailed)?;
        if !levels.levels.iter().any(|level| level == effort) {
            return Err(HarnessError::SubmitFailed(format!(
                "Pi does not support effort `{effort}` for the current model"
            )));
        }
        let response = transport
            .request(json!({"type":"set_thinking_level", "level":effort}))
            .await
            .map_err(HarnessError::SubmitFailed)?;
        if !response.success {
            return Err(HarnessError::SubmitFailed(
                response
                    .error
                    .unwrap_or_else(|| "Pi effort update rejected".to_string()),
            ));
        }
        let state: PiSessionState = response_data(
            transport
                .request(json!({"type":"get_state"}))
                .await
                .map_err(HarnessError::SubmitFailed)?,
        )
        .map_err(HarnessError::SubmitFailed)?;
        if state.thinking_level != effort {
            return Err(HarnessError::SubmitFailed(format!(
                "Pi rejected or clamped effort `{effort}` (effective `{}`)",
                state.thinking_level
            )));
        }
        let mut config = live.config.lock().await;
        config.effort = Some(effort.to_string());
        write_sidecar(
            &pi_state_path(&live.project_dir, &live.sid),
            &live.identity,
            &config,
        )?;
        live.cached_status.lock().unwrap().effort = Some(effort.to_string());
        Ok(())
    }
}

async fn wait_for_bridge_ready(
    transport: Arc<PiTransport>,
    events: &mut broadcast::Receiver<PiTransportEvent>,
) -> Result<Vec<String>, String> {
    loop {
        match events.recv().await {
            Ok(PiTransportEvent::Event(PiEvent::ExtensionUiRequest(request))) => {
                if request.method == "setStatus" {
                    let status_key = request
                        .payload
                        .get("statusKey")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let status_text = request.payload.get("statusText").and_then(Value::as_str);
                    if let Some(names) = parse_ready_status(status_key, status_text)? {
                        return Ok(names);
                    }
                }
                resolve_ui_request(Arc::clone(&transport), request).await?;
            }
            Ok(PiTransportEvent::Event(PiEvent::ExtensionError { event, error })) => {
                return Err(format!("Pi bridge extension `{event}` failed: {error}"));
            }
            Ok(PiTransportEvent::Error(error)) => return Err(error),
            Ok(PiTransportEvent::Event(_)) => {}
            Err(broadcast::error::RecvError::Lagged(count)) => {
                return Err(format!(
                    "Pi bridge readiness subscriber lagged by {count} records"
                ));
            }
            Err(broadcast::error::RecvError::Closed) => {
                return Err("Pi child closed before bridge readiness".to_string());
            }
        }
    }
}

/// Answer a Pi extension UI request. Status/notify methods are
/// fire-and-forget; interactive dialogs are not part of the product and are
/// cancelled so Pi never blocks on a prompt nobody can see.
async fn resolve_ui_request(
    transport: Arc<PiTransport>,
    request: PiExtensionUiRequest,
) -> Result<(), String> {
    match request.method.as_str() {
        "notify" | "setStatus" | "setWidget" | "setTitle" | "set_editor_text" => Ok(()),
        _ => {
            if transport.is_alive() {
                transport
                    .send(json!({
                        "type": "extension_ui_response",
                        "id": request.id,
                        "cancelled": true,
                    }))
                    .await
            } else {
                Ok(())
            }
        }
    }
}

/// Flush coalesced streaming deltas as one display-only `ItemUpdated` pulse.
fn flush_pending_delta(
    live: &LiveSession,
    pending: &mut String,
    flush_at: &mut Option<tokio::time::Instant>,
) {
    *flush_at = None;
    if pending.is_empty() {
        return;
    }
    let chunk = std::mem::take(pending);
    let _ = live.event_tx.send(ThreadEvent::ItemUpdated {
        item: crate::ThreadItem {
            id: format!("{}-stream", live.sid),
            details: crate::ThreadItemDetails::AgentMessage(chunk),
        },
    });
}

#[async_trait]
impl HarnessAdapter for PiRpcAdapter {
    fn name(&self) -> &'static str {
        PI_RPC_ADAPTER_NAME
    }

    fn vendor(&self) -> AgentVendor {
        self.vendor
    }

    async fn start_thread(
        &self,
        spec: &AgentSpecBrief,
        ctx: &SpawnCtx,
    ) -> Result<ThreadHandle, HarnessError> {
        if let Some(mode) = ctx.mode.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            return Err(crate::execution::spawn_pick_refused(
                "mode",
                mode,
                "Pi has no session-mode axis (DSH agent presets only today)",
            ));
        }
        // Serialize concurrent starts for the same sid: without this two
        // spawns can each miss `lookup`, spawn a child on the same transcript,
        // and the second `insert` orphans the first child.
        let lock = self.start_lock_for(&ctx.sid);
        let _start_guard = lock.lock().await;
        self.start_impl(spec, ctx).await
    }

    async fn submit_turn_routed(
        &self,
        h: &ThreadHandle,
        input: TurnInput,
        _routing: TurnRouting,
    ) -> Result<TurnSubmission, HarnessError> {
        let text = match input {
            TurnInput::UserText(text) => text,
            other => {
                return Err(HarnessError::SubmitFailed(format!(
                    "Pi RPC does not support turn input {other:?}"
                )))
            }
        };
        let live = self.lookup(&h.identity).ok_or_else(|| {
            HarnessError::ThreadDied(format!("Pi session {} is not live", h.identity))
        })?;
        Self::wait_not_settling(&live).await;
        let (turn_id, disposition, permit, command) = {
            let mut state = live.translate.lock().unwrap();
            if let Some(active) = state.translator.active_turn_id().map(str::to_string) {
                // Pi's follow_up shares the active `agent_settled` epoch, so a
                // `Queue` request rides the steer and is reported as
                // `Injected` (`TurnRouting` contract: preference, not refusal).
                let gate = state.completion.as_ref().ok_or_else(|| {
                    HarnessError::Io("Pi active turn is missing completion gate".into())
                })?;
                let permit = gate.reserve().ok_or_else(|| {
                    HarnessError::SubmitFailed("Pi turn is already settling".into())
                })?;
                (
                    active,
                    TurnDisposition::Injected,
                    permit,
                    json!({"type":"steer", "message":text}),
                )
            } else {
                let seq = PI_TURN_SEQ.fetch_add(1, Ordering::Relaxed);
                let turn_id = format!("pi-{}-{seq}", live.sid);
                let (gate, permit) = CompletionGate::new_reserved();
                state
                    .translator
                    .begin(turn_id.clone())
                    .map_err(HarnessError::SubmitFailed)?;
                state.completion = Some(gate);
                (
                    turn_id,
                    TurnDisposition::Started,
                    permit,
                    json!({"type":"prompt", "message":text}),
                )
            }
        };
        let transport = live.transport.read().await.clone();
        let response = transport.request(command).await;
        match response {
            Ok(response) if response.success => {
                let submission = match disposition {
                    TurnDisposition::Started => TurnSubmission::started(TurnId(turn_id)),
                    TurnDisposition::Injected => TurnSubmission::injected(TurnId(turn_id)),
                    TurnDisposition::Queued => unreachable!(),
                };
                Ok(submission.hold_completion(permit))
            }
            Ok(response) => {
                if disposition == TurnDisposition::Started {
                    let mut state = live.translate.lock().unwrap();
                    state.translator.cancel();
                    state.completion.take();
                }
                Err(HarnessError::SubmitFailed(response.error.unwrap_or_else(
                    || format!("Pi {} request rejected", response.command),
                )))
            }
            Err(error) => {
                if disposition == TurnDisposition::Started {
                    let mut state = live.translate.lock().unwrap();
                    state.translator.cancel();
                    state.completion.take();
                }
                Err(if transport.is_alive() {
                    HarnessError::SubmitFailed(error)
                } else {
                    HarnessError::ThreadDied(error)
                })
            }
        }
    }

    fn events(&self, h: &ThreadHandle) -> BoxStream<'static, ThreadEvent> {
        let Some(live) = self.lookup(&h.identity) else {
            return Box::pin(futures::stream::empty());
        };
        let receiver = live.event_tx.subscribe();
        Box::pin(futures::stream::unfold(
            receiver,
            |mut receiver| async move {
                match receiver.recv().await {
                    Ok(event) => Some((event, receiver)),
                    Err(broadcast::error::RecvError::Lagged(count)) => Some((
                        ThreadEvent::Error(ThreadErrorEvent {
                            kind: "protocol".to_string(),
                            message: format!("Pi canonical event stream lagged by {count}"),
                        }),
                        receiver,
                    )),
                    Err(broadcast::error::RecvError::Closed) => None,
                }
            },
        ))
    }

    fn event_attachment(&self) -> crate::EventAttachment {
        // Pi's RPC sidecar publishes canonical events on a broadcast channel;
        // `events()` re-looks-up the live session and subscribes afresh.
        crate::EventAttachment::Rebuildable
    }

    async fn rebuild_tool_surface(
        &self,
        _h: &ThreadHandle,
    ) -> Result<crate::ToolSurfaceRebuild, HarnessError> {
        Ok(crate::ToolSurfaceRebuild::RespawnRequired {
            reason: "the patele bridge reads its endpoint from the child environment, fixed at \
             spawn (`ManagedSessionBridge`) — `/new` rebuilds the tool face"
                .to_string(),
        })
    }

    async fn resume_thread(&self, persistent_id: &str) -> Result<ThreadHandle, HarnessError> {
        if let Some(live) = self.lookup(persistent_id) {
            if live.transport.read().await.is_alive() {
                return Ok(thread_handle(
                    &live,
                    pi_state_path(&live.project_dir, &live.sid),
                ));
            }
        }
        let recipe = self
            .known
            .lock()
            .unwrap()
            .get(persistent_id)
            .cloned()
            .ok_or_else(|| HarnessError::NotImplemented {
                reason: format!(
                    "Pi resume of `{persistent_id}` needs SpawnCtx; call start_thread, which is sidecar-resume aware"
                ),
            })?;
        self.start_impl(&recipe.spec, &recipe.ctx).await
    }

    /// Daemon shutdown: let go of the Pi child without stopping it (stdin
    /// EOF + no kill; body record kept for the next daemon).
    async fn detach_thread(&self, h: &ThreadHandle) -> Result<DetachOutcome, HarnessError> {
        let live = self.live.lock().unwrap().remove(&h.identity);
        let Some(live) = live else {
            return Ok(DetachOutcome::NotApplicable);
        };
        if let Some(task) = live.event_task.lock().unwrap().take() {
            task.abort();
        }
        let transport = live.transport.read().await.clone();
        let pid = transport.detach().await;
        tracing::info!(
            sid = %live.sid,
            ?pid,
            "pi-rpc: body detached (left running; record kept for the next daemon)"
        );
        // Pi's rpc turn state lives in the sidecar; whether a turn was mid-flight
        // at detach is not tracked here, so report it conservatively.
        Ok(DetachOutcome::Detached {
            pid,
            in_flight: false,
        })
    }

    async fn close_thread(&self, h: &ThreadHandle) -> Result<(), HarnessError> {
        let live = self.live.lock().unwrap().remove(&h.identity);
        let Some(live) = live else {
            return Ok(());
        };
        let transport = live.transport.read().await.clone();
        if let Some(task) = live.event_task.lock().unwrap().take() {
            task.abort();
        }
        transport
            .close()
            .await
            .map_err(HarnessError::ShutdownFailed)
    }

    async fn handle_directive(
        &self,
        h: &ThreadHandle,
        directive: Directive,
    ) -> Result<DirectiveOutcome, HarnessError> {
        let live = self.lookup(&h.identity).ok_or_else(|| {
            HarnessError::ThreadDied(format!("Pi session {} is not live", h.identity))
        })?;
        let selected = directive
            .choice
            .as_ref()
            .and_then(|choice| choice.ids.first())
            .cloned()
            .unwrap_or_else(|| directive.args.trim().to_string());
        match directive.name.as_str() {
            "compact" => {
                let mut command = json!({"type":"compact"});
                if !directive.args.trim().is_empty() {
                    command["customInstructions"] = Value::String(directive.args);
                }
                let response = live
                    .transport
                    .read()
                    .await
                    .request(command)
                    .await
                    .map_err(HarnessError::SubmitFailed)?;
                if !response.success {
                    return Err(HarnessError::SubmitFailed(
                        response
                            .error
                            .unwrap_or_else(|| "Pi compaction rejected".into()),
                    ));
                }
                Ok(DirectiveOutcome::Done {
                    receipt: "Pi context compacted".to_string(),
                })
            }
            "model" if selected.is_empty() => {
                let response = live
                    .transport
                    .read()
                    .await
                    .request(json!({"type":"get_available_models"}))
                    .await
                    .map_err(HarnessError::SubmitFailed)?;
                let models: PiAvailableModels =
                    response_data(response).map_err(HarnessError::SubmitFailed)?;
                Ok(DirectiveOutcome::NeedsChoice(ChoicePrompt {
                    token: "pi-model".to_string(),
                    title: "Choose Pi model".to_string(),
                    options: models
                        .models
                        .into_iter()
                        .map(|model| ChoiceOption {
                            id: model.canonical_id(),
                            label: if model.name.is_empty() {
                                model.canonical_id()
                            } else {
                                model.name
                            },
                        })
                        .collect(),
                    multi: false,
                }))
            }
            "model" => {
                self.apply_model(&live, &selected).await?;
                Ok(DirectiveOutcome::Done {
                    receipt: format!("Pi model set to {selected}"),
                })
            }
            "effort" | "thinking" if selected.is_empty() => {
                let response = live
                    .transport
                    .read()
                    .await
                    .request(json!({"type":"get_available_thinking_levels"}))
                    .await
                    .map_err(HarnessError::SubmitFailed)?;
                let levels: PiThinkingLevels =
                    response_data(response).map_err(HarnessError::SubmitFailed)?;
                Ok(DirectiveOutcome::NeedsChoice(ChoicePrompt {
                    token: "pi-effort".to_string(),
                    title: "Choose Pi effort".to_string(),
                    options: levels
                        .levels
                        .into_iter()
                        .map(|level| ChoiceOption {
                            id: level.clone(),
                            label: level,
                        })
                        .collect(),
                    multi: false,
                }))
            }
            "effort" | "thinking" => {
                self.apply_effort(&live, &selected).await?;
                Ok(DirectiveOutcome::Done {
                    receipt: format!("Pi effort set to {selected}"),
                })
            }
            "role" => {
                self.restart_role(live, &selected).await?;
                Ok(DirectiveOutcome::Done {
                    receipt: if selected.is_empty() {
                        "Pi role cleared".to_string()
                    } else {
                        format!("Pi role set to {selected}")
                    },
                })
            }
            "interrupt" => {
                self.interrupt_turn(h).await?;
                Ok(DirectiveOutcome::Done {
                    receipt: "Pi turn interrupted".to_string(),
                })
            }
            "new" | "clear" => Ok(DirectiveOutcome::Redirect {
                hint: "Use /new to create a new patele sid".to_string(),
            }),
            name => {
                let response = live
                    .transport
                    .read()
                    .await
                    .request(json!({"type":"get_commands"}))
                    .await
                    .map_err(HarnessError::SubmitFailed)?;
                let commands = response_data::<Value>(response)
                    .map_err(HarnessError::SubmitFailed)?
                    .get("commands")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if commands
                    .iter()
                    .any(|command| command.get("name").and_then(Value::as_str) == Some(name))
                {
                    let text = if directive.args.trim().is_empty() {
                        format!("/{name}")
                    } else {
                        format!("/{name} {}", directive.args)
                    };
                    let turn = self.submit_turn(h, TurnInput::UserText(text)).await?;
                    Ok(DirectiveOutcome::Turn(turn))
                } else {
                    Ok(DirectiveOutcome::Rejected {
                        reason: format!(
                            "Pi RPC does not advertise `/{name}`; TUI-only commands are unavailable"
                        ),
                    })
                }
            }
        }
    }

    async fn thread_status(&self, h: &ThreadHandle) -> Result<ThreadStatus, HarnessError> {
        let live = self.lookup(&h.identity).ok_or_else(|| {
            HarnessError::ThreadDied(format!("Pi session {} is not live", h.identity))
        })?;
        let transport = live.transport.read().await.clone();
        let query = async {
            tokio::join!(
                transport.request(json!({"type":"get_state"})),
                transport.request(json!({"type":"get_session_stats"}))
            )
        };
        let Ok((Ok(state), Ok(stats))) = tokio::time::timeout(Duration::from_secs(2), query).await
        else {
            return Ok(live.cached_status.lock().unwrap().clone());
        };
        let (Ok(state), Ok(stats)) = (
            response_data::<PiSessionState>(state),
            response_data::<PiSessionStats>(stats),
        ) else {
            return Ok(live.cached_status.lock().unwrap().clone());
        };
        let expected_session_file = live.config.lock().await.session_file.clone();
        if state.session_id != live.identity
            || stats.session_id != live.identity
            || Path::new(&stats.session_file) != expected_session_file
        {
            return Ok(live.cached_status.lock().unwrap().clone());
        }
        let status = ThreadStatus {
            model: state.model.as_ref().map(PiModel::canonical_id),
            effort: Some(state.thinking_level),
            context: stats.context_usage.map(context_from_pi),
            goal: None,
            stop_hook_blocks: None,
            // Carry the spawn-seeded stamp: this refresh describes the SAME
            // thread (`docs-local/issues/#14②`).
            generation: live.cached_status.lock().unwrap().generation,
        };
        *live.cached_status.lock().unwrap() = status.clone();
        write_status_file(&live.project_dir, &live.sid, &status);
        Ok(status)
    }

    fn thread_is_live(&self, h: &ThreadHandle) -> bool {
        let Some(live) = self.lookup(&h.identity) else {
            return false;
        };
        live.transport
            .try_read()
            .map(|transport| transport.is_alive())
            // A brief config/restart lock is not evidence the child died.
            .unwrap_or(true)
    }

    async fn interrupt_turn(&self, h: &ThreadHandle) -> Result<(), HarnessError> {
        let live = self.lookup(&h.identity).ok_or_else(|| {
            HarnessError::ThreadDied(format!("Pi session {} is not live", h.identity))
        })?;
        let response = live
            .transport
            .read()
            .await
            .request(json!({"type":"abort"}))
            .await
            .map_err(HarnessError::SubmitFailed)?;
        if response.success {
            Ok(())
        } else {
            Err(HarnessError::SubmitFailed(
                response
                    .error
                    .unwrap_or_else(|| "Pi abort rejected".to_string()),
            ))
        }
    }

    async fn set_session_title(
        &self,
        target: &SessionTitleTarget,
        title: &str,
    ) -> Result<TitleSync, HarnessError> {
        let Some(thread) = &target.thread else {
            // No live body to talk to (a stopped / released session). Pi keeps
            // the name as an append-only `session_info` entry in the
            // transcript, so write exactly that entry — the same thing Pi's own
            // `/name` / RPC `set_session_name` appends — and `pi --resume` /
            // Pi's picker read it back immediately.
            let Some(file) = crate::execution::title_sync::resolve_pi_transcript(
                &target.project_dir,
                &target.sid,
                &target.vendor_uuid,
            ) else {
                return Ok(TitleSync::Deferred(
                    "no Pi transcript found for this session".to_string(),
                ));
            };
            return match crate::execution::pi_sessions::append_pi_session_name(&file, title) {
                Ok(_) => Ok(TitleSync::Pushed),
                Err(err) => Ok(TitleSync::Deferred(format!(
                    "Pi transcript update failed: {err}"
                ))),
            };
        };
        let live = self.lookup(&thread.identity).ok_or_else(|| {
            HarnessError::ThreadDied(format!("Pi session {} is not live", thread.identity))
        })?;
        let response = live
            .transport
            .read()
            .await
            .request(json!({"type":"set_session_name", "name":title}))
            .await
            .map_err(HarnessError::SubmitFailed)?;
        if response.success {
            Ok(TitleSync::Pushed)
        } else {
            Err(HarnessError::SubmitFailed(
                response
                    .error
                    .unwrap_or_else(|| "Pi title update rejected".to_string()),
            ))
        }
    }
}

fn context_from_pi(context: PiContextUsage) -> ContextUsage {
    ContextUsage {
        used_tokens: context.tokens,
        window_tokens: context.context_window,
        source: ContextSource::Probed,
    }
}

fn thread_handle(live: &LiveSession, sidecar_path: PathBuf) -> ThreadHandle {
    ThreadHandle {
        vendor: live.vendor,
        mode: ExecutionMode::Chat,
        identity: live.identity.clone(),
        started_at: Utc::now(),
        raw_extras: json!({
            "adapter": PI_RPC_ADAPTER_NAME,
            "protocol": "rpc",
            "vendor_uuid": live.identity,
            "sid": live.sid,
            "pi_state": sidecar_path,
        }),
    }
}

fn pi_state_path(project_dir: &Path, sid: &str) -> PathBuf {
    project_dir
        .join(".patele")
        .join("chat")
        .join(sid)
        .join("pi-state.json")
}

/// The last model pi actually ran for a session, from its persisted
/// `status.json` (the status tap records every model/effort switch and the
/// model each turn ran on). The gateway uses this so a daemon-restart resume
/// re-spawns at the model the user actually set, not the role default.
/// `None` for a session that never ran or never settled on a model; ids
/// containing `<`/`>` are legacy synthetic markers, and `default` is the
/// picker's own unresolved label — neither is a real model id.
pub fn persisted_session_model(project_dir: &Path, sid: &str) -> Option<String> {
    read_status_file(project_dir, sid)
        .and_then(|s| s.model)
        .filter(|m| {
            let m = m.trim();
            !m.is_empty()
                && !m.contains('<')
                && !m.contains('>')
                && !m.eq_ignore_ascii_case("default")
        })
}

fn read_sidecar(path: &Path) -> Result<Option<PiStateSidecar>, HarnessError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            HarnessError::SpawnFailed(format!("read {}: {error}", path.display()))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(HarnessError::Io(format!(
            "read {}: {error}",
            path.display()
        ))),
    }
}

fn write_sidecar(path: &Path, identity: &str, config: &LiveConfig) -> Result<(), HarnessError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(&PiStateSidecar {
        session_id: identity.to_string(),
        session_file: config.session_file.clone(),
        pi_version: config.pi_version.clone(),
        role_prompt_sha: config.role_prompt_sha.clone(),
        model: config.model.clone(),
        effort: config.effort.clone(),
        role: config.role.clone(),
    })
    .map_err(|error| HarnessError::Io(format!("serialize Pi sidecar: {error}")))?;
    atomic_write_durable(path, &body).map_err(|error| HarnessError::Io(error.to_string()))
}

fn turns_have_history(project_dir: &Path, sid: &str) -> bool {
    project_dir
        .join(".patele")
        .join("chat")
        .join(sid)
        .join("turns.jsonl")
        .metadata()
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false)
}

/// `(size, mtime)` of a vendor binary — a cheap identity for the version it
/// answers. Changes whenever the binary is upgraded/replaced (or a test
/// rewrites its fake), so a cached answer can never go stale.
type VersionFingerprint = (u64, Option<std::time::SystemTime>);

/// Cached `--version` answers, keyed by resolved binary path.
///
/// Running `pi-bolt --version` costs ~50 ms and upstream `pi --version` ~300 ms
/// (a whole Node start) — paid on EVERY session spawn and role restart before
/// this cache, which is a real slice of spawn latency for a probe whose answer
/// only changes when the binary itself changes.
static VERSION_CACHE: std::sync::OnceLock<StdMutex<HashMap<String, (VersionFingerprint, String)>>> =
    std::sync::OnceLock::new();

/// Resolve a binary name to a real path for fingerprinting: a path stays as
/// given; a bare name is looked up on `PATH` and `~/.local/bin` (the same
/// fallback [`spawn_spec::vendor_bin`] uses).
fn resolve_executable_path(bin: &str) -> Option<PathBuf> {
    let candidate = Path::new(bin);
    if candidate.is_absolute() || bin.contains('/') {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/bin"));
    }
    dirs.into_iter()
        .map(|dir| dir.join(bin))
        .find(|path| path.is_file())
}

fn version_fingerprint(path: &Path) -> Option<VersionFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

async fn probe_version(bin: &str) -> Result<String, HarnessError> {
    let resolved = resolve_executable_path(bin);
    let cache_key = resolved
        .as_deref()
        .unwrap_or_else(|| Path::new(bin))
        .to_string_lossy()
        .into_owned();
    let fingerprint = resolved.as_deref().and_then(version_fingerprint);
    if let Some(fingerprint) = fingerprint {
        let cache = VERSION_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
        if let Some((cached, version)) = cache.lock().unwrap().get(&cache_key) {
            if *cached == fingerprint {
                return Ok(version.clone());
            }
        }
    }
    let output = tokio::process::Command::new(bin)
        .arg("--version")
        .output()
        .await
        .map_err(|error| HarnessError::SpawnFailed(spawn_error_message(bin, error)))?;
    if !output.status.success() {
        return Err(HarnessError::SpawnFailed(format!(
            "`{bin} --version` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let version = raw
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .find(|part| part.chars().filter(|character| *character == '.').count() >= 2)
        .ok_or_else(|| HarnessError::SpawnFailed(format!("unrecognised Pi version `{raw}`")))?;
    let mut numbers = version
        .split('.')
        .filter_map(|part| part.parse::<u64>().ok());
    let parsed = (
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
    );
    if parsed < MIN_PI_VERSION {
        return Err(HarnessError::SpawnFailed(format!(
            "Pi {version} is unsupported; upgrade to >= 0.83.0"
        )));
    }
    let version = version.to_string();
    if let Some(fingerprint) = fingerprint {
        let cache = VERSION_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
        cache
            .lock()
            .unwrap()
            .insert(cache_key, (fingerprint, version.clone()));
    }
    Ok(version)
}

/// Probe the models Pi currently offers **without creating or resuming a
/// session** — what the web settings "reload" (`POST /api/v1/reload`) runs so a
/// model/provider configured in Pi after the last spawn shows up immediately,
/// instead of waiting for the next session handshake.
///
/// It speaks the same `get_available_models` RPC as the spawn handshake (the
/// user's own Pi config, keys and extension-registered providers are read
/// fresh by a new `pi` process), so rows are identical to what a spawn would
/// record. Metadata only: `--no-session` writes no transcript, plus
/// `--no-tools --no-mcp --no-context-files --no-skills --no-prompt-templates`
/// so the probe starts fast and touches no session state.
pub async fn probe_available_models(
    vendor: AgentVendor,
    cwd: &Path,
) -> Result<Vec<crate::model_catalog::CatalogModel>, String> {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
    let spec = PiSpawnSpec {
        bin: vendor_bin(vendor),
        args: [
            "--mode",
            "rpc",
            "--no-session",
            "--no-mcp",
            "--no-tools",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect(),
        env: Vec::new(),
        cwd: cwd.to_path_buf(),
    };
    let transport = PiTransport::connect_stdio(&spec).await?;
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, async {
        let response = transport
            .request_with_timeout(json!({"type": "get_available_models"}), PROBE_TIMEOUT)
            .await?;
        let models: PiAvailableModels = response_data(response)?;
        if models
            .models
            .iter()
            .any(|model| model.id.is_empty() || model.provider.is_empty())
        {
            return Err("Pi model probe returned an invalid model".to_string());
        }
        Ok::<_, String>(catalog_models(&models))
    })
    .await;
    let _ = transport.close().await;
    match outcome {
        Ok(result) => result,
        Err(_) => Err(format!(
            "Pi did not answer get_available_models within {}s",
            PROBE_TIMEOUT.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_session_title_on_a_stopped_session_appends_pi_session_info() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path().join("proj");
        let transcript = tmp.path().join("transcript.jsonl");
        let body = [
            serde_json::json!({"type":"session","version":3,"id":"patele-s7","timestamp":"2026-01-01T00:00:00Z","cwd":project}),
            serde_json::json!({"type":"message","id":"leaf0001","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"hi"}}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&transcript, body + "\n").unwrap();
        let dir = project.join(".patele").join("chat").join("s7");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pi-state.json"),
            serde_json::json!({ "sessionId": "patele-s7", "sessionFile": transcript }).to_string(),
        )
        .unwrap();

        let adapter = PiRpcAdapter::new(AgentVendor::Pi, Arc::new(|_, _| Ok(None)));
        let target = SessionTitleTarget {
            sid: "s7".into(),
            vendor_uuid: "patele-s7".into(),
            project_dir: project.clone(),
            thread: None,
        };
        let sync = adapter
            .set_session_title(&target, "Renamed while stopped")
            .await
            .unwrap();
        assert_eq!(sync, TitleSync::Pushed);
        let latest =
            crate::execution::pi_sessions::latest_pi_session_name(&transcript).expect("entry");
        assert_eq!(latest.name.as_deref(), Some("Renamed while stopped"));
        // Pi's own reader sees it as the session title too.
        assert_eq!(
            crate::execution::pi_sessions::parse_pi_session_file(&transcript)
                .unwrap()
                .title
                .as_deref(),
            Some("Renamed while stopped")
        );
    }

    #[test]
    fn sidecar_reads_legacy_snake_case_and_writes_camel_case() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("pi-state.json");
        std::fs::write(
            &path,
            r#"{"session_id":"pi-uuid","session_file":"/tmp/s.jsonl","pi_version":"","role":""}"#,
        )
        .unwrap();
        let legacy = read_sidecar(&path).unwrap().expect("legacy sidecar parses");
        assert_eq!(legacy.session_id, "pi-uuid");
        assert_eq!(legacy.session_file, PathBuf::from("/tmp/s.jsonl"));

        // Round-trip write emits the camelCase shape Pi sidecars use.
        let config = LiveConfig {
            role: String::new(),
            role_prompt_path: None,
            role_prompt_sha: None,
            model: None,
            effort: None,
            session_file: PathBuf::from("/tmp/s.jsonl"),
            pi_version: String::new(),
            ctx: SpawnCtx::default(),
        };
        write_sidecar(&path, "pi-uuid", &config).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"sessionId\": \"pi-uuid\""), "{raw}");
        assert!(raw.contains("\"sessionFile\": \"/tmp/s.jsonl\""), "{raw}");
        assert!(read_sidecar(&path).unwrap().is_some());
    }

    #[test]
    fn null_context_tokens_stay_unknown_and_probed() {
        let context = context_from_pi(PiContextUsage {
            tokens: None,
            context_window: 200_000,
        });
        assert_eq!(context.used_tokens, None);
        assert_eq!(context.window_tokens, 200_000);
        assert_eq!(context.source, ContextSource::Probed);
        assert_eq!(context.pct(), None);
    }

    /// `--version` is cached per binary (validated by size+mtime) so a spawn
    /// does not pay the vendor binary's startup cost on every session; a
    /// replaced binary (or rewritten fake) is re-probed, and failures are
    /// never cached.
    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_is_cached_until_the_binary_changes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("runs.log");
        let script = tmp.path().join("fake-version.sh");
        let write_script = |version: &str, exit: i32| {
            let body = format!(
                "#!/bin/sh\necho run >> \"{}\"\necho {version}\nexit {exit}\n",
                marker.display()
            );
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let runs = || {
            std::fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let bin = script.to_string_lossy().into_owned();

        write_script("0.83.0", 0);
        assert_eq!(probe_version(&bin).await.unwrap(), "0.83.0");
        assert_eq!(runs(), 1);
        // Same binary → served from the cache, no second execution.
        assert_eq!(probe_version(&bin).await.unwrap(), "0.83.0");
        assert_eq!(runs(), 1, "second probe must not spawn the binary again");

        // A different binary (size/mtime changed) is re-probed.
        std::thread::sleep(std::time::Duration::from_millis(10));
        write_script("1.2.0", 0);
        assert_eq!(probe_version(&bin).await.unwrap(), "1.2.0");
        assert_eq!(runs(), 2, "a replaced binary must be re-probed");

        // Failures are never cached: a broken binary is retried each time.
        std::thread::sleep(std::time::Duration::from_millis(10));
        write_script("0.83.0", 1);
        assert!(probe_version(&bin).await.is_err());
        assert!(probe_version(&bin).await.is_err());
        assert_eq!(runs(), 4, "failed probes must be retried, not cached");
    }
}
