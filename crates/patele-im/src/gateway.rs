//! v8.1 IM gateway route table.
//!
//! This module owns the chat-local `project ⇄ session` state that sits
//! above the older `@handle -> mailbox` router. It is deliberately
//! daemon-agnostic: tests drive it with a fake [`HarnessAdapter`], and
//! the daemon can wire the same state machine into real transports.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use patele_core::config::PateleConfig;
use patele_core::projects::{create_project, validate_slug_format, NewProject};
use patele_core::{HotConfig, PatelePaths, RoleDetail};
use patele_harness::execution::pi_sessions::{list_pi_sessions, PiSessionFile};
use patele_harness::execution::session_body::{self, BodyProbe, SessionBody};
#[cfg(test)]
use patele_harness::read_session_meta;
use patele_harness::{
    apply_title, atomic_write_durable, chat_session_name, format_tokens, list_session_metas,
    parse_chat_session_name, truncate_title, write_session_meta, AgentSpecBrief, AgentVendor,
    ChoicePrompt, ChoiceSelection, DetachOutcome, Directive, DirectiveOutcome, EventAttachment,
    HarnessAdapter, HarnessError, PermissionMode, ProcessBackend, RunningTask, SessionMeta,
    SessionOrigin, SessionProtocol, SessionTitleTarget, SpawnCtx, ThreadEvent, ThreadHandle,
    ThreadItemDetails, ThreadStatus, TitleSource, TitleSync, TurnDisposition, TurnInput,
    TurnRouting, UnobservedTurnCtx,
};
use serde::{Deserialize, Serialize};

use crate::pending::InteractionOrigin;
use crate::transport::{ChannelAttachment, ChoiceReply, MessageOption, OptionWeight};
use crate::BotRegistration;

/// Resolve a live thread status after the caller has dropped the gateway
/// lock. Adapter failures are observational gaps, never request failures.
pub async fn resolved_thread_status(
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    thread: ThreadHandle,
    sid: &str,
) -> patele_harness::ThreadStatus {
    match adapter.thread_status(&thread).await {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(%sid, %err, "thread_status failed; reporting empty status");
            patele_harness::ThreadStatus::default()
        }
    }
}

/// v0.8.7 review-fix (R-M6) — a typed "the named role has no
/// `.claude/agents/<role>.md`" error so create paths can distinguish a
/// caller mistake (bad/unseeded role ⇒ a 4xx in the web API) from a genuine
/// internal failure (adapter spawn error, fs error ⇒ 500). `start_session`
/// returns `anyhow::Result`, so this is surfaced via `anyhow::Error` and the
/// web handler recovers it with `downcast_ref::<RoleNotFound>()`.
#[derive(Debug, Clone, thiserror::Error)]
#[error("role 不存在:.claude/agents/{role}.md 未找到;先用 /role <已存在的角色> 或 `patele role add {role}` 创建")]
pub struct RoleNotFound {
    /// The role stem that was requested but has no persona file.
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct ChatKey {
    channel: String,
    chat_id: String,
    user_id: String,
    /// The platform thread a message lives in, on a channel that gives every
    /// agent session its own thread ([`crate::transport::Channel::session_threads`],
    /// chat). A thread is the session's TAB inside the conversation — the IM
    /// twin of the web console's per-session tab: session FOCUS is per thread,
    /// while ownership, ACL and the current project stay per conversation
    /// (`chat_id`). `None` on every other channel, and on every owner/identity
    /// key (see [`canonical_owner`]), so a single-stream chat is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
}

impl ChatKey {
    fn new(channel: &str, chat_id: &str, user_id: &str) -> Self {
        Self {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            user_id: user_id.to_string(),
            thread: None,
        }
    }

    /// The same conversation key, placed in `thread` (an empty id is no
    /// thread: a provider without one must not mint an empty "tab").
    fn with_thread(mut self, thread: Option<&str>) -> Self {
        self.thread = thread.filter(|t| !t.is_empty()).map(str::to_string);
        self
    }

    /// This key with its thread dropped — the conversation it belongs to.
    fn conversation(&self) -> ChatKey {
        self.clone().with_thread(None)
    }

    /// v0.8.18 柱2 — canonical owner identity (`"channel:chat_id"`) recorded on
    /// a project this chat creates. The `chat_id` is the free per-chat identity
    /// (Telegram chat_id / chat open_id); `user_id` is excluded so the project
    /// is owned by the CHAT, not a single member of it.
    fn identity(&self) -> String {
        format!("{}:{}", self.channel, self.chat_id)
    }

    /// Parse `"channel:chat_id"` back into a `ChatKey`. Returns `None` if the
    /// string doesn't contain a colon.
    fn from_identity(s: &str) -> Option<Self> {
        let (channel, chat_id) = s.split_once(':')?;
        Some(Self::new(channel, chat_id, chat_id))
    }

    /// The key the per-chat FOCUS tables ([`FocusRoutes`]) are addressed by:
    /// the CHAT, exactly as [`Self::identity`] defines it, with `user_id`
    /// normalized away.
    ///
    /// `docs-local/issues/#14①` — the focus maps used to be keyed by the full
    /// `(channel, chat_id, user_id)` triple, so ONE Telegram chat could hold
    /// TWO routes at once: an inbound message writes `user_id = <sender
    /// username>`, while everything that reconstructs a chat from a session's
    /// persisted `meta.owner` goes through [`Self::from_identity`] — whose
    /// input deliberately carries no `user_id` — and so reads/writes `user_id
    /// = chat_id`. A focused session that answered an INTERNAL turn (a
    /// delegation completion notification, whose `plan_unlocked_turn` resets
    /// `reply_to` to the owner-shaped key) therefore looked up the OTHER key,
    /// read as out-of-focus, and had its IM leg dropped — the human saw the
    /// answer on the web console and nothing on Telegram.
    ///
    /// Focus follows ownership: the chat is the unit, not one member of it.
    /// This is the CONVERSATION scope — the thread is dropped too, because the
    /// conversation's current project is shared by all of its threads.
    fn focus_key(&self) -> ChatKey {
        ChatKey::new(&self.channel, &self.chat_id, &self.chat_id)
    }

    /// [`Self::focus_key`] with the thread KEPT — the THREAD scope session
    /// focus is addressed by. On a channel without threads this is the very
    /// same key, so a single-stream chat routes exactly as before.
    fn thread_focus_key(&self) -> ChatKey {
        self.focus_key().with_thread(self.thread.as_deref())
    }
}

/// Which slice of a conversation one [`FocusRoutes`] table addresses. Chosen
/// at construction — there is no default, because the wrong scope is a silent
/// routing bug rather than a compile error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusScope {
    /// One route per conversation (`current_project`): every thread of a
    /// conversation works in the same project.
    Conversation,
    /// One route per thread (`current_session`): a thread is a session's tab,
    /// so each thread talks to its own session. Identical to `Conversation`
    /// for a channel that never passes a thread.
    Thread,
}

/// A per-chat FOCUS table — `current_project` (chat → the project it is
/// working in) and `current_session` (chat → the session it is talking to).
///
/// A type rather than a bare `BTreeMap` so key normalization has exactly ONE
/// home ([`Self::key`], per the table's [`FocusScope`]): the inner map is
/// private and every accessor takes a plain `&ChatKey` and normalizes it here,
/// so a reader or writer added later is covered by construction rather than by
/// remembering. Both tables use it — they share the key shape and differ only
/// in scope (`current_project` per conversation, `current_session` per thread).
///
/// Cheap to clone (`Arc`): each detached event pump keeps its own handle to the
/// session table to answer "is this session still its chat's focus?".
#[derive(Debug, Clone)]
struct FocusRoutes {
    scope: FocusScope,
    inner: Arc<std::sync::RwLock<BTreeMap<ChatKey, String>>>,
}

impl FocusRoutes {
    fn new(scope: FocusScope) -> Self {
        Self {
            scope,
            inner: Arc::default(),
        }
    }

    /// The ONE key normalization every accessor (and [`Self::load_saved`])
    /// goes through: the chat, never a member of it, at this table's scope.
    fn key(&self, chat: &ChatKey) -> ChatKey {
        match self.scope {
            FocusScope::Conversation => chat.focus_key(),
            FocusScope::Thread => chat.thread_focus_key(),
        }
    }

    /// Read the table, RECOVERING a poisoned lock.
    ///
    /// A panic under the lock leaves a `BTreeMap` that is still structurally
    /// sound — these critical sections are a single map operation — so the
    /// honest response is to carry on, not to drop the caller's work. Dropping
    /// it would be the very bug this type exists to prevent: a lost route reads
    /// back as "this chat has no session", which spawns a phantom one or routes
    /// the next message to the wrong sid.
    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<ChatKey, String>> {
        self.inner.read().unwrap_or_else(|poisoned| {
            tracing::error!("patele-im: focus route table lock was poisoned; reading through it");
            poisoned.into_inner()
        })
    }

    /// [`Self::read`]'s write twin — same recovery, same reason.
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<ChatKey, String>> {
        self.inner.write().unwrap_or_else(|poisoned| {
            tracing::error!("patele-im: focus route table lock was poisoned; writing through it");
            poisoned.into_inner()
        })
    }

    /// What this chat is currently pointed at, if anything.
    fn get(&self, chat: &ChatKey) -> Option<String> {
        self.read().get(&self.key(chat)).cloned()
    }

    fn contains(&self, chat: &ChatKey) -> bool {
        self.get(chat).is_some()
    }

    /// Point this chat at `value`, replacing whatever it pointed at before.
    ///
    /// On the thread scope a session lives in ONE thread of a conversation:
    /// binding it to this thread unbinds it from the conversation's other
    /// threads, which are returned so the caller can tell them. Otherwise
    /// the session's later output would follow whichever thread last drove it
    /// and the thread the human knows it by would silently go quiet. Always
    /// empty for a chat without a thread and on the conversation scope.
    fn set(&self, chat: &ChatKey, value: impl Into<String>) -> Vec<ChatKey> {
        let key = self.key(chat);
        let value = value.into();
        let mut map = self.write();
        let mut displaced = Vec::new();
        if self.scope == FocusScope::Thread && key.thread.is_some() {
            map.retain(|other, v| {
                let moved = *v == value
                    && other.thread.is_some()
                    && other.thread != key.thread
                    && other.channel == key.channel
                    && other.chat_id == key.chat_id;
                if moved {
                    displaced.push(other.clone());
                }
                !moved
            });
        }
        map.insert(key, value);
        displaced
    }

    fn remove(&self, chat: &ChatKey) {
        self.write().remove(&self.key(chat));
    }

    /// Is `sid` the session this chat is talking to right now?
    fn is_focused(&self, chat: &ChatKey, value: &str) -> bool {
        self.read().get(&self.key(chat)).is_some_and(|v| v == value)
    }

    /// The threads of conversation `(channel, chat_id)` whose route points at
    /// `value` — at most one, since [`Self::set`] moves a session rather than
    /// copying it. Always empty for a channel that never passes a thread.
    fn threads_bound_to(&self, channel: &str, chat_id: &str, value: &str) -> Vec<String> {
        self.read()
            .iter()
            .filter(|(chat, v)| chat.channel == channel && chat.chat_id == chat_id && *v == value)
            .filter_map(|(chat, _)| chat.thread.clone())
            .collect()
    }

    /// Drop every route whose VALUE fails `keep`.
    fn retain_values(&self, mut keep: impl FnMut(&str) -> bool) {
        self.write().retain(|_, v| keep(v));
    }

    /// [`Self::retain_values`]' two-argument twin, for a predicate that also
    /// needs the chat (an ACL re-check). The key handed to `keep` is already
    /// normalized, so it names the chat and never a single member.
    fn retain(&self, mut keep: impl FnMut(&ChatKey, &str) -> bool) {
        self.write().retain(|chat, v| keep(chat, v));
    }

    fn values(&self) -> Vec<String> {
        self.read().values().cloned().collect()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    /// The whole table, for persistence.
    fn saved_routes(&self) -> Vec<SavedGatewayRoute> {
        self.read()
            .iter()
            .map(|(chat, value)| SavedGatewayRoute {
                chat: chat.clone(),
                value: value.clone(),
            })
            .collect()
    }

    /// Replace the whole table from a persisted snapshot.
    ///
    /// `routing.json` written before the key was chat-scoped can hold two rows
    /// for one chat (see [`ChatKey::focus_key`]); they collapse onto the same
    /// key here and `rank` decides the survivor — the HIGHEST rank wins, and
    /// `None` disqualifies a row outright (a route the caller would only
    /// delete a moment later is not a candidate at all). Ranks compare only
    /// within one chat, so a caller may rank on whatever it knows.
    ///
    /// Order in the file is the serialized BTreeMap's key order, NOT time, so
    /// the caller must rank on the value itself: a stale route must never
    /// shadow the live one, whichever way the rows happened to be written.
    fn load_saved<R: Ord>(
        &self,
        saved: Vec<SavedGatewayRoute>,
        mut rank: impl FnMut(&ChatKey, &str) -> Option<R>,
    ) {
        let mut collapsed: BTreeMap<ChatKey, (R, String)> = BTreeMap::new();
        for route in saved {
            let key = self.key(&route.chat);
            let Some(candidate) = rank(&key, &route.value) else {
                continue;
            };
            match collapsed.get(&key) {
                Some((incumbent, _)) if *incumbent >= candidate => {}
                _ => {
                    collapsed.insert(key, (candidate, route.value));
                }
            }
        }
        let mut routes: BTreeMap<ChatKey, String> = collapsed
            .into_iter()
            .map(|(chat, (_, value))| (chat, value))
            .collect();
        if self.scope == FocusScope::Thread {
            // The restore path holds the same invariant [`Self::set`] does: a
            // session lives in ONE thread of a conversation. Keys iterate in
            // ascending thread order, so the last one seen per
            // `(conversation, session)` is its most recent thread — keep that,
            // drop the rest, whatever the file says.
            let mut home: BTreeMap<(String, String, String), ChatKey> = BTreeMap::new();
            for (chat, value) in routes.iter().filter(|(chat, _)| chat.thread.is_some()) {
                home.insert(
                    (chat.channel.clone(), chat.chat_id.clone(), value.clone()),
                    chat.clone(),
                );
            }
            routes.retain(|chat, value| {
                chat.thread.is_none()
                    || home.get(&(chat.channel.clone(), chat.chat_id.clone(), value.clone()))
                        == Some(chat)
            });
        }
        *self.write() = routes;
    }
}

/// `slug -> tenant project principal` resolved once per ACL pass (`None` =
/// operator-owned / unowned, i.e. no principal to inherit). The session gate
/// runs per LIVE session, and each resolution is a `state.json` read, so the
/// filters that walk the whole fleet thread one of these through instead of
/// re-reading the same project N times. See
/// [`Gateway::memoized_tenant_project_owner`] for why it never becomes a field.
type ProjectPrincipalMemo = std::collections::HashMap<String, Option<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnOrigin {
    User,
    Internal,
}

/// Who asked for a session's turns, in the shapes the delivery paths need.
///
/// `by_turn` answers "who asked for turn X" and is consumed at the vendor turn
/// boundary — only the events that carry a turn id (a failure) can use it.
/// `latest` answers "who asked the question this session is answering NOW",
/// which is what IM egress needs: an ordinary assistant answer carries no turn
/// id, and an answer nobody in the chat asked for must not be pushed into that
/// chat. Both are written by the same `record`, so they cannot drift.
///
/// "Now" is the RUNNING turn, never merely the newest submission: an internal
/// line parked behind a human's turn used to take the session's route the
/// moment it was accepted, so the human's still-running turn answered into the
/// owner's web console and never reached the chat that asked (#242). `parked`
/// holds such a line's route until its own turn opens ([`Self::open`]).
#[derive(Debug, Default)]
struct TurnOrigins {
    by_turn: BTreeMap<String, TurnOrigin>,
    latest: TurnOrigin,
    /// Internal follow-ups waiting behind the running turn, in submission
    /// order, each with the reply route its own answer takes.
    parked: std::collections::VecDeque<(String, ChatKey)>,
}

/// Parked routes kept at most. A queued line normally opens under its own id
/// and leaves with that turn; this bounds the rows of lines whose turn never
/// opens in this session entry's life (the body was stopped or released with
/// them still parked, or an adapter never reports the queued id opening).
const PARKED_ROUTES_MAX: usize = 64;

impl Default for TurnOrigin {
    /// A session nobody has submitted to yet has no patele-authored question
    /// pending; the fail-open direction for delivery is "a human is waiting".
    fn default() -> Self {
        Self::User
    }
}

/// The vendor channel of every submission whose caller names none, whatever
/// its origin: `Inject`. A human's message joins the running turn (they are
/// steering work they can see), and so does a patele-authored delegation
/// completion notification — an idle parent starts a turn with it, a busy one
/// reads it inside the turn it is running.
///
/// Notifications used to be parked behind the running turn and delivered at
/// its boundary, on the premise that pi shows a mid-turn stdin line to the
/// model twice (as a queued-command preview, then again as the next prompt).
/// The current CLI does not: transcripts show every mid-turn line read once, as
/// a `queued_command` inside the running turn. Parking therefore bought
/// nothing and cost everything — a planner that stayed in one 6h40m turn saw
/// none of its hires' completions until that turn ended (GitHub #220).
///
/// Only the CHANNEL changes. The origin stays `Internal`, so an injected
/// notification does not re-address the running turn's reply route
/// ([`TurnOrigins::record`], #242). A vendor without a native mid-turn channel
/// queues it and reports the disposition it actually used. A distinct turn of
/// its own is a dispatcher's explicit choice (`agent{routing:"queue"}`), never
/// a default.
const DEFAULT_ROUTING: TurnRouting = TurnRouting::Inject;

/// What one submission asks for: WHO is asking (the delivery-side fact) and
/// WHICH vendor channel to use (the submit-side one).
///
/// The two used to be one axis — routing was derived from the origin and from
/// nothing else — so an A2A dispatch could not be a steer without also claiming
/// that somebody in the child's chat had asked for it. `TurnOrigin::User` is
/// what puts a session's answer back into its IM thread, so borrowing it for
/// routing would push every delegated task's answer at a human who never asked
/// (issue #194 / v0.10.1, the `has_addressee` gate). Two axes, one default:
/// [`DEFAULT_ROUTING`] decides for every caller that has no opinion, so a new
/// submit path keeps today's behaviour without naming it (issue #197 D).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TurnIntent {
    origin: TurnOrigin,
    routing: TurnRouting,
}

impl TurnIntent {
    fn pending(self) -> crate::pending_turns::PendingIntent {
        crate::pending_turns::PendingIntent {
            internal: self.origin == TurnOrigin::Internal,
            routing: self.routing,
        }
    }

    /// The default channel ([`DEFAULT_ROUTING`]) for a line from `origin`.
    fn from_origin(origin: TurnOrigin) -> Self {
        Self {
            origin,
            routing: DEFAULT_ROUTING,
        }
    }

    /// A caller that knows which channel it wants — an `agent{sid,task}`
    /// dispatch, which is a steer by default (`routing:"inject"`) and a
    /// distinct follow-up turn on request (`routing:"queue"`).
    fn routed(origin: TurnOrigin, routing: TurnRouting) -> Self {
        Self { origin, routing }
    }
}

impl TurnOrigins {
    /// Book one accepted submission and say whether it re-addresses the
    /// session now: `Some(route)` is the reply route to install at once, `None`
    /// leaves the current one standing.
    ///
    /// A human's line always re-addresses: they are in the conversation now,
    /// whether their line started a turn or steers the running one. An
    /// internal line (a delegation completion notification, an A2A task)
    /// re-addresses only the turn it STARTED. Joined into a running turn, it
    /// is not that turn's question — whoever asked it is still owed the answer
    /// — and parked behind one, it takes over when its own turn opens.
    fn record(
        &mut self,
        turn_id: String,
        origin: TurnOrigin,
        disposition: TurnDisposition,
        route: ChatKey,
    ) -> Option<ChatKey> {
        match (origin, disposition) {
            (TurnOrigin::User, _) => {
                self.by_turn.insert(turn_id, origin);
                self.latest = origin;
                Some(route)
            }
            (TurnOrigin::Internal, TurnDisposition::Started) => {
                // Internal is already the lookup default, so it is not stored:
                // the map holds only the rows a lookup could not infer.
                self.by_turn.remove(&turn_id);
                self.latest = origin;
                Some(route)
            }
            (TurnOrigin::Internal, TurnDisposition::Injected) => None,
            (TurnOrigin::Internal, TurnDisposition::Queued) => {
                if self.parked.len() >= PARKED_ROUTES_MAX {
                    self.parked.pop_front();
                }
                self.parked.push_back((turn_id, route));
                None
            }
        }
    }

    /// A turn opened: if it is a parked internal line, it is now the question
    /// being answered, so its route becomes the session's. Lines parked before
    /// it have opened already (the queue is FIFO); they are dropped. Any other
    /// turn (a submitted one, a vendor continuation) changes nothing.
    fn open(&mut self, turn_id: &str) -> Option<ChatKey> {
        let at = self.parked.iter().position(|(id, _)| id == turn_id)?;
        let (_, route) = self.parked.drain(..=at).next_back()?;
        self.latest = TurnOrigin::Internal;
        Some(route)
    }

    /// Consume the origin of a known execution id. Missing identity is never
    /// inferred from the remaining user-only entries: internal ids are
    /// intentionally absent from that map (see [`Self::record`]).
    fn take(&mut self, turn_id: Option<&str>) -> TurnOrigin {
        match turn_id {
            Some(id) => self.by_turn.remove(id).unwrap_or(TurnOrigin::Internal),
            None => TurnOrigin::Internal,
        }
    }
}

#[derive(Clone)]
struct GatewaySession {
    /// Monotonic live-entry epoch. Every replacement gets a fresh value;
    /// unlocked vendor work must present the epoch it planned against before
    /// committing any result.
    generation: u64,
    id: String,
    /// Chat that created the session.
    owner: ChatKey,
    project: String,
    role: String,
    vendor: AgentVendor,
    /// v0.8.11 E2 — the session's protocol axis (`stream-json` default /
    /// `terminal`). Selects the adapter via the factory; remembered so a
    /// `/role` re-spawn and a daemon-restart resume re-bind the same adapter.
    protocol: SessionProtocol,
    /// v0.8.11 §七 ② — the host axis, reserved for v0.9 (`local` only today;
    /// not exposed via UI/CLI). Carried so the schema is forward-shaped.
    host: String,
    /// v0.8.7 W2 (DB.1) — per-session permission posture (`skip` default /
    /// `hitl`). Remembered so a `/role` re-spawn and a daemon-restart resume
    /// re-apply the same mode (and the same hook install).
    permission_mode: PermissionMode,
    /// v0.8.7 review-fix (R-M1) — per-session secret minted at first spawn and
    /// injected into the session's MCP env as `PATELE_CHAT_SECRET`. The session
    /// gate authenticates a forwarded `session_*` caller by matching the secret
    /// it presents (with its sid) against this stored value (see
    /// [`Gateway::verify_session_principal`]).
    /// Persisted across daemon restarts so the live session's env still matches.
    /// HONEST SCOPE: only raises the bar under the single-uid full-trust model
    /// — not a hard boundary (see `patele_core::session_secret`).
    secret: String,
    handle: String,
    thread: ThreadHandle,
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    /// Count of VISIBLE answers (final assistant text / error) produced. The
    /// turn-timeout watchdog reads it to know the turn ANSWERED (→ stop
    /// watching, never interrupt).
    visible_events: Arc<AtomicU64>,
    /// Count of ANY pump event (assistant delta, tool-use, progress, …) — a
    /// liveness signal. The watchdog resets its idle clock whenever this
    /// ticks, so a turn that is actively streaming work is never mistaken for
    /// a stall. Only TRUE silence (no event at all for the idle window) trips
    /// the interrupt. Distinct from `visible_events`, which counts only final
    /// answers.
    activity_events: Arc<AtomicU64>,
    /// Where this session's replies go (option ①: whoever last drove it).
    /// Starts at `owner`; updated on `/use` and on every submit so a turn
    /// sent from web replies to web, one from Telegram replies to Telegram.
    /// Shared with the detached event pump / watchdog so they route live.
    reply_to: Arc<std::sync::Mutex<ChatKey>>,
    /// The inbound IM `message_id` whose 👀 ack reaction is still pending
    /// removal for the in-flight turn, or `None` when no ack is outstanding.
    /// Set (= `Some(message_id)`) when an IM turn is dispatched (alongside
    /// emitting `Reaction{on:true}`); the detached event pump TAKEs it on the
    /// turn's first event and emits `Reaction{on:false}` to clear the 👀.
    /// Shared (`Arc<Mutex>`) so the pump reads/clears the same cell the submit
    /// path set. Web turns never set it (web has no reaction). Fires exactly
    /// once per turn (TAKE → None). Best-effort: a lost clear just leaves a
    /// stale 👀, never affects delivery.
    pending_reaction: Arc<std::sync::Mutex<Option<String>>>,
    /// v0.8.19 — `/status` fleet-health tracking. When a real **Turn** is
    /// submitted (the Turn branch of `submit_resolved`, NOT a directive) this
    /// is set to `Some(Instant::now())`; the event pump clears it to `None` on
    /// every terminal canonical boundary. `/status` reads it to know whether a turn
    /// is in flight (→ 🔵 working, showing `now - start`) or the session is
    /// idle (`None` → 🟢). Shared (`Arc<Mutex>`) so the detached pump clears
    /// the same cell the submit path set. PULL-only signal — read ONLY through
    /// [`Gateway::live_turn`] (which every activity surface goes through), and
    /// nothing acts on it: it decides no control flow, only what a reader is
    /// told the session is doing.
    turn_started_at: Arc<std::sync::Mutex<Option<Instant>>>,
    /// v0.9 T5 — set when a user turn is mirrored while a prior turn is still
    /// in flight (mid-turn steer). Cleared on the terminal boundary after the
    /// experience writer reads it. Shared with `mirror_user_turn` + pump.
    steered_this_turn: Arc<AtomicBool>,
    /// Whether this session's patele TOOL FACE has been rebuilt since the
    /// current daemon started — see [`Gateway::prime_tool_surface`].
    ///
    /// Starts `false` for EVERY session, including one this daemon just
    /// spawned: whether a given child predates the current endpoint is not
    /// something the gateway can tell (a satellite may hold a child across a
    /// main-daemon restart, and a local child can start in the seconds before
    /// the web bind is listening), and the cost of assuming the worst is one
    /// control request per session per daemon lifetime.
    tool_face_primed: Arc<AtomicBool>,
    /// v0.8.19 — timestamp of the most recent pump event for this session
    /// (set next to the `activity_events` tick, on EVERY event). `/status`
    /// derives the 🔴 stuck state the same way the turn-timeout watchdog does:
    /// a turn is in flight (`turn_started_at == Some`) yet the last event is
    /// older than the idle window (`gateway_turn_timeout_duration`) ⇒ silent ⇒
    /// STUCK. Shared so the pump and `/status` read the same cell.
    last_event_at: Arc<std::sync::Mutex<Option<Instant>>>,
    /// v0.8.19 — the latest compact activity summary (`read×16·bash×8` form,
    /// NOT the full progress text) for the in-flight turn, computed by the
    /// SAME [`crate::progress::ProgressFold`] the IM status message uses (so the
    /// two never drift). Updated by the pump whenever the fold changes; cleared
    /// to `None` on `TurnCompleted`. `/status` appends it on the 🔵 working line.
    latest_activity: Arc<std::sync::Mutex<Option<String>>>,
    /// v0.8.x (concurrency review §4.1 P1) — the in-flight turn's watchdog
    /// arm: `Some((turn_id, start_visible_events))` from the moment the turn is
    /// known to be RUNNING (`after_turn_submitted` for a `Started`/`Injected`
    /// submission; the pump's canonical `TurnStarted` for one that was queued
    /// behind a predecessor) until the session's own event pump either sees it
    /// answer (`visible_events` moves past `start_visible_events`) or fires the
    /// one-shot stall warning for it. A queued turn is never armed — it is not
    /// silent, it is waiting.
    /// Folds the old detached per-turn `spawn_turn_timeout_watchdog` task into
    /// the pump's own `tokio::select!` loop (one fewer task per turn); kept
    /// separate from `turn_started_at` (directive-driven turns intentionally
    /// never touch that field, but DID get a watchdog before this fold — this
    /// preserves that).
    watched_turn: Arc<std::sync::Mutex<Option<(String, u64)>>>,
    /// Who asked for the turns this session is running — see [`TurnOrigins`].
    /// Human IM/web submit paths record `User`; A2A/delegation/pending-drain
    /// paths record `Internal`.
    turn_origins: Arc<std::sync::Mutex<TurnOrigins>>,
    /// v0.9.0 W2 (F2) — delegation parent sid (the spawner's principal). `None`
    /// for a human-created (root) session. Mirrors `meta.parent_sid`, kept
    /// in-memory so the guardrail child/delegated counts + the stop-descendant
    /// walk are pure live-map scans (no per-session meta read).
    parent_sid: Option<String>,
    /// v0.9.0 W2 (F2/F5) — delegation depth (root = 0; child = parent + 1).
    /// Mirrors `meta.delegation_depth`; the source for a child's depth on its
    /// next spawn and the `delegation.max_depth` guardrail.
    delegation_depth: u32,
    /// When this live-map entry was installed (every insertion sets it fresh).
    /// The FLOOR of the idle-release clock: `last_event_at` alone would read a
    /// just-resumed session — which has produced no pump event yet — as
    /// infinitely idle and release it the moment it becomes resident.
    resident_since: Instant,
}

#[derive(Clone)]
struct UnlockedTurnPlan {
    session: GatewaySession,
    generation: u64,
    project_dir: PathBuf,
    project_paths: Option<PatelePaths>,
    session_catalog: Arc<crate::session_catalog::SessionCatalog>,
    has_event_sink: bool,
    origin: TurnOrigin,
    /// Where this line's answer goes once it is the turn being answered —
    /// installed at plan time or by the commit ([`address_submission`]).
    reply_route: ChatKey,
    user_text: String,
    start_visible_events: u64,
    requested_routing: TurnRouting,
    provisional_inject: bool,
    prior_steered: bool,
    prime_tool_surface: bool,
    /// Snapshot of [`Gateway::reply_wait`] taken while the lock was held, so
    /// the unlocked commit does not have to re-read it (or re-read the env).
    reply_wait: std::time::Duration,
}

/// How often a paneless session's pump mirrors a mid-turn "still working"
/// heartbeat into `progress.jsonl`.
///
/// The row only has to keep the session's newest event younger than
/// [`patele_core::stall::STALL_WARN_SECONDS`] (5 min), and it is written from
/// the pump's hot path — one per minute leaves a 5× margin without turning
/// every streamed token into a disk write and a file lock.
const TURN_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a boundary the adapter marked
/// [`patele_harness::TurnContinuation::Replay`] is held before it is delivered
/// as the answer to the requests bound to it.
///
/// When pi does re-run an injected line, it pops the queue the instant the
/// turn ends and the replay turn's first `assistant` message follows within
/// model latency — seconds, not minutes. When it does not (the model already
/// answered the queued-command preview inside the turn, which is what the
/// excore s1190 transcript shows), nothing ever comes. Long enough that a real
/// replay under load is not mistaken for silence; short enough that a parent
/// waiting on `notify:final` is woken within the minute instead of never.
const REPLAY_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Snapshot used by the pure live-capacity eviction selector.
///
/// `last_active` is the PERSISTED `meta.json.last_active` (RFC3339,
/// lexically sortable), refreshed on every completed turn by
/// `refresh_session_activity_meta` — deliberately NOT the in-process
/// `GatewaySession::last_event_at` (`Instant`), which resets to `None` every
/// time a session is (re)constructed in memory (daemon restart, cold `/use`
/// resume). Under the old `Instant`-based ranking, `None` was treated as
/// "newest" (a reasonable default for a session that TRULY just spawned), but
/// a rebuilt/restored session also starts at `None` despite having a real,
/// possibly ancient, history — making a long-dormant-but-still-live session
/// permanently eviction-immune (it always looked "freshest") while genuinely
/// recently-used sessions got evicted around it. `last_active` fixes this: it
/// is accurate across restarts/rebuilds because it lives on disk, not in the
/// process. Empty (unreadable/never-written meta) sorts FIRST — a fail-safe
/// toward evictable, not toward immunity.
#[derive(Debug, Clone)]
struct LiveCapacityCandidate {
    sid: String,
    idle: bool,
    last_active: String,
}

/// Select the least-recently-active eligible live session. Idle sessions are
/// always preferred; busy sessions are considered only when no idle candidate
/// remains. Among ties, an older (lexically smaller) `last_active` wins; a sid
/// compare is the final deterministic tiebreak. Sids in `excluded` are
/// filtered before ordering.
fn select_live_capacity_eviction(
    candidates: &[LiveCapacityCandidate],
    excluded: &HashSet<String>,
) -> Option<String> {
    candidates
        .iter()
        .filter(|candidate| !excluded.contains(&candidate.sid))
        .min_by(|a, b| {
            b.idle
                .cmp(&a.idle)
                .then_with(|| a.last_active.cmp(&b.last_active))
                .then_with(|| a.sid.cmp(&b.sid))
        })
        .map(|candidate| candidate.sid.clone())
}

/// Why a session left the live map. Both residency policies release through
/// the same core; this is the only thing that differs, and it rides all the
/// way out to the durable `session_evicted` event and the live lifecycle
/// frame so an operator can tell a burst-cap eviction from a routine
/// idle release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseReason {
    /// `sessions.max_live` was reached and this was the LRU eligible session.
    Capacity,
    /// Nobody spoke to it for its harness's `sessions.idle_release_secs`.
    Idle,
}

impl ReleaseReason {
    fn as_str(self) -> &'static str {
        match self {
            ReleaseReason::Capacity => "capacity",
            ReleaseReason::Idle => "idle",
        }
    }
}

/// One resident session as BOTH residency policies see it — the single
/// snapshot idle release and capacity eviction rank over, taken under one
/// brief lock and consumed after it drops.
#[derive(Clone)]
struct ResidencySnapshot {
    sid: String,
    /// Live-entry epoch, presented back when releasing so a session replaced
    /// between snapshot and release is never stopped stale.
    generation: u64,
    /// Vendor wire name — the key `sessions.idle_release_by_vendor` uses.
    vendor: String,
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    thread: ThreadHandle,
    turn_in_flight: bool,
    /// Persisted `meta.json::last_active` (see [`LiveCapacityCandidate`]).
    last_active: String,
    /// Time since the later of "installed in the live map" and "last event".
    idle_for: std::time::Duration,
}

/// The sids whose vendor reports a turn-OUTLIVING task still running
/// (background shell / workflow / async agent). Adapter round-trips, so this
/// runs OFF the gateway lock; `running_tasks` is an in-memory snapshot clone
/// for every adapter that implements it and `vec![]` for the rest.
async fn outliving_task_sids(snapshot: &[ResidencySnapshot]) -> HashSet<String> {
    let mut out = HashSet::new();
    for row in snapshot {
        if row
            .adapter
            .running_tasks(&row.thread)
            .await
            .iter()
            .any(|task| task.outlives_turn())
        {
            out.insert(row.sid.clone());
        }
    }
    out
}

/// Project the shared residency snapshot onto the capacity selector's ranking
/// inputs. A session carrying a turn-outliving background task ranks as BUSY
/// even between turns: its process is still doing real work, so it must not be
/// picked ahead of a genuinely quiet session.
fn live_capacity_candidates(
    snapshot: &[ResidencySnapshot],
    outliving: &HashSet<String>,
) -> Vec<LiveCapacityCandidate> {
    snapshot
        .iter()
        .map(|row| LiveCapacityCandidate {
            sid: row.sid.clone(),
            idle: !row.turn_in_flight && !outliving.contains(&row.sid),
            last_active: row.last_active.clone(),
        })
        .collect()
}

#[derive(Debug, Clone)]
struct GatewayRouteTemplate {
    channel: String,
    chat_id: String,
    project: String,
    role: String,
    vendor: AgentVendor,
    handle: String,
}

/// How a platform's operator roster was configured. `Named` lists the owner's
/// chats; `Wildcard` (`"*"`) is an explicit "anyone may talk", which names
/// nobody and therefore grants nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OperatorBinding {
    Named(BTreeSet<String>),
    Wildcard,
}

/// What [`Gateway::bind_operator_allowlist`] made of an allowlist — the daemon
/// turns this into a startup warning when a reachable bot names no owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorBindingKind {
    /// Concrete chat ids: those chats are the operator.
    Named,
    /// `"*"` — the bot is open, so nobody is the operator through it.
    Wildcard,
    /// No allowlist at all (pre-configuration / open mode): the legacy
    /// single-operator assumption still applies.
    Unconfigured,
}

/// Who a frontend chat speaks for. Resolved once, in [`Gateway::principal`],
/// and consumed by every ACL decision — the IM twin of the web
/// [`crate::auth::Identity`]. `Guest` is the fail-closed default: an
/// unrecognised chat is never the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Principal {
    /// The box owner: the admin web console, or a chat NAMED in a global bot's
    /// operator roster.
    Operator,
    /// A registered per-user tenant (`user:<id>`), via its own bot or web token.
    Tenant(String),
    /// Reached a bot but is named nowhere. Owns only what it creates.
    Guest(String),
}

/// In-memory v8.1 route table for one daemon process.
pub struct Gateway {
    adapter_factory: Arc<
        dyn Fn(AgentVendor, SessionProtocol) -> Arc<dyn HarnessAdapter + Send + Sync> + Send + Sync,
    >,
    default_project: String,
    /// v0.8.21 Wave-2 — persisted gateway ROUTING snapshot
    /// (`~/.patele/state/gateway/routing.json`): per-chat focus + the set of
    /// sids that were live at last persist. Session CONTENT lives in each
    /// session's `meta.json` (the SoT), never here. `None` ⇒ in-memory only.
    routing_path: Option<PathBuf>,
    /// The `$PATELE_HOME` this daemon was given, for state that is
    /// DAEMON-scoped rather than project- or session-scoped — today the
    /// per-vendor account-usage catalog ([`patele_harness::usage_catalog`]).
    /// Injected (never re-derived from the environment) so a test writes into
    /// its tempdir and can never touch a real home; `None` ⇒ in-memory only,
    /// which costs a unit-test gateway nothing but a cold cache.
    state_root: Option<PathBuf>,
    routing_persist_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes only post-spawn capacity checks and live-map installation.
    /// Vendor startup remains concurrent while two completed spawns cannot
    /// both consume the same apparent free slot.
    capacity_admission_lock: Arc<tokio::sync::Mutex<()>>,
    /// v0.8.21 Wave-2 — persisted monotonic session-id counter
    /// (`~/.patele/state/sessions/next-sid`). Its own file so "sid never
    /// reused" survives a wiped routing table / purged meta.json set.
    next_sid_path: Option<PathBuf>,
    /// Persisted THREAD-generation counter (`state/sessions/next-generation`).
    /// Its own file for the same reason `next_sid_path` is — see
    /// [`Gateway::next_live_generation`]. `None` ⇒ in-memory only.
    next_generation_path: Option<PathBuf>,
    /// Daemon-wide monotonic scheduled-message counter (`d{n}`).
    next_scheduled_path: Option<PathBuf>,
    /// v0.8.21 Wave-2 — sids that were live at last persist, stashed by
    /// `load_state` (sync) for the async `resume_restored_sessions` step to
    /// cold-start rebuild from their `meta.json`. Drained once on startup.
    restore_pending: Vec<String>,
    /// 2026-08-19 (one sid, one body) — sessions whose OS body is alive but
    /// not driven by this daemon (it outlived the daemon that spawned it).
    /// Never in `sessions` at the same time; the body watcher moves a sid
    /// out of here (rebuild by sid) once the body has exited. See
    /// [`DetachedBody`].
    detached: BTreeMap<String, DetachedBody>,
    /// Sids whose stale body record was found GONE at rebuild time: the body
    /// exited while no daemon was watching, so the watcher runs a post-mortem
    /// recovery (`recover_and_report`) for them on its next tick.
    post_mortem_pending: Vec<(String, String, PathBuf, SessionBody)>,
    /// Wakes the body watcher early (a new detached sid, a post-mortem).
    body_watch_notify: Arc<tokio::sync::Notify>,
    /// The end of each detached body patele is carrying out, keyed by sid:
    /// in progress, done (with what it left running) or failed. A std mutex
    /// so a kill task without the gateway can hand its result over; the
    /// watcher waits for that hand-over before it reports or rebuilds.
    body_ends: Arc<std::sync::Mutex<HashMap<String, BodyEnd>>>,
    projects: BTreeMap<String, PathBuf>,
    /// The chats that speak for the box OWNER, per platform (`"telegram"` →
    /// `{"339498819"}`, `"chat"` → `{"ou_…"}`). Fed from each global bot's
    /// credential allowlist by the daemon (see [`Self::bind_operator_chats`]).
    ///
    /// The operator is a NAMED principal: reaching a bot never confers it.
    /// Before this, `project_acl_identity` returned admin for every chat that
    /// was not a tenant bot, so the transport allowlist silently doubled as the
    /// privilege grant — and an OPEN bot (empty list, or chat's `"*"` wildcard)
    /// handed operator rights to anyone who found it. An unnamed chat is a
    /// [`Principal::Guest`] instead: it owns only what it creates and sees no
    /// project, so it cannot reach anything of the owner's or a tenant's.
    operator_chats: BTreeMap<String, OperatorBinding>,
    /// Live channel names whose provider renders option buttons, as the
    /// daemon reported them ([`Self::bind_channel_buttons`]). Empty until the
    /// daemon binds its channel set — every chat then gets plain-text pickers.
    button_channels: BTreeSet<String>,
    /// Live channel names whose provider gives every session its own thread
    /// ([`crate::transport::Channel::session_threads`]), as the daemon
    /// reported them ([`Self::bind_channel_threads`]). In such a channel a
    /// command typed at the channel level presets the NEXT session instead of
    /// starting one, so a session's thread always opens with the person's
    /// first real message ([`Self::preset_next_session`]).
    thread_channels: BTreeSet<String>,
    /// The preset for a conversation's next session (`/new …` or `/use <sid>`
    /// typed at the channel level of a threaded channel), keyed by the
    /// conversation; consumed by the next top-level message, whose thread the
    /// session then lives in.
    next_session_presets: BTreeMap<ChatKey, String>,
    /// conversation → its current project ([`FocusScope::Conversation`]: every
    /// thread of a conversation works in the same project).
    current_project: FocusRoutes,
    /// chat → its current/focused session id, per THREAD on a channel that
    /// threads sessions ([`FocusScope::Thread`]). Shared (`Arc<RwLock>` inside
    /// [`FocusRoutes`]) so the detached event pumps can read it to label
    /// *out-of-band* answers/errors — i.e. async events from a session that is
    /// no longer the chat's focus, which otherwise masquerade as the current
    /// session in the single IM stream (v0.8.10 routing-isolation fix).
    current_session: FocusRoutes,
    sessions: BTreeMap<String, GatewaySession>,
    /// Process-wide allocator for [`GatewaySession::generation`]. It is not a
    /// persisted identity; it only fences races within this daemon lifetime.
    next_session_generation: u64,
    /// Epoch reservations for absent-session rebuilds. Apply must still own
    /// the reservation and observe no live replacement before installing.
    rebuild_reservations: BTreeMap<String, u64>,
    new_session_reservations: BTreeMap<String, u64>,
    /// In-flight delegated plans count toward fan-out/project guardrails even
    /// before their concurrently-starting vendor processes enter `sessions`.
    delegation_spawn_reservations: BTreeMap<String, DelegationSpawnReservation>,
    /// O(1) sid-to-meta index. All live-session reads stay off the filesystem;
    /// stopped sessions pay one lazy scan on the first true miss only.
    session_catalog: Arc<crate::session_catalog::SessionCatalog>,
    /// Ledger nodes for hand-started clients that enrolled over `POST /mcp`
    /// (`sid → meta`, `managed_by: external`; see [`crate::external_nodes`]).
    ///
    /// Deliberately NOT rows in `sessions`: that map is the set of sessions
    /// patele holds a thread for, so every driveable surface (dispatch, steer,
    /// capacity eviction, budget, tool-face prime, event pump) stays correct
    /// without checking anything — an external client simply is not in the
    /// collection they iterate. The unification happens one level up, in the
    /// LEDGER: same sid namespace, same `meta.json`, same tree ([`SessionView`]
    /// carries `driveable` so a consumer can tell the two apart).
    ///
    /// In-memory by nature: an entry stands for a live client PROCESS, and a
    /// daemon restart already ended every one of those. Cold start therefore
    /// starts empty while each `meta.json` stays on disk as audit — see
    /// [`Self::recover_routing_from_meta`], which excludes them from the
    /// rebuild set rather than resurrecting a process that is gone.
    external_nodes: BTreeMap<String, SessionMeta>,
    templates: Vec<GatewayRouteTemplate>,
    next_session: u64,
    next_scheduled: u64,
    /// Durable scheduled rows indexed by globally unique short id.
    scheduled_items: BTreeMap<String, ScheduledEntry>,
    /// Scheduled ids whose fire has begun in this daemon life. An id stays
    /// here until its row is completed or failed, so a fire that panicked
    /// between delivery and bookkeeping is never sent again on the next
    /// pass (at most once per daemon life; a restart re-reads the store).
    scheduled_firing: HashSet<String>,
    /// Wakes the lightweight next-fire timer after create/cancel/GC.
    scheduled_notify: Arc<tokio::sync::Notify>,
    event_sink: Option<GatewayEventSink>,
    /// Broadcast tee of every [`GatewayEvent`] the gateway emits (V0.8.6 —
    /// fix #2). The IM delivery path stays on the mpsc `event_sink`; this
    /// fan-out lets the web layer subscribe a per-session SSE stream
    /// (filtered by [`GatewayEvent::sid`]) without touching that path.
    /// Created up front (in [`new_with_factory`](Self::new_with_factory)) so
    /// [`subscribe_events`](Self::subscribe_events) works even before a sink
    /// is wired or on the standalone path. The pump tees through
    /// [`GatewayEventSink`]; the held sender is the source for new receivers.
    events_broadcast: tokio::sync::broadcast::Sender<GatewayEvent>,
    /// Set once the daemon begins a clean stop, before it aborts the
    /// delivery consumer: a pump's last send then meets a closed sink, which
    /// is expected and logged quietly instead of as a delivery outage.
    /// Shared with every [`GatewayEventSink`] this gateway hands out.
    event_delivery_closing: Arc<std::sync::atomic::AtomicBool>,
    event_pumps: BTreeMap<String, tokio::task::JoinHandle<()>>,
    /// Outstanding choice prompts (v0.8.5 D3/D4/D6). Its own lock — held
    /// separately from the gateway so a long External await (D6, W2) never
    /// blocks gateway inbound. The daemon injects a shared `Arc` (also
    /// handed to the mcp.sock handler) via [`Gateway::set_pending`]; tests
    /// get the default fresh registry.
    pending: Arc<tokio::sync::Mutex<crate::pending::PendingInteractions>>,
    /// Path context for `/newproject` (scaffold + config-registry write).
    /// `None` in unit tests that don't exercise project creation; the
    /// daemon sets it via [`Gateway::enable_project_creation`].
    project_paths: Option<PatelePaths>,
    /// How long a paneless turn waits for the vendor's first event before
    /// answering without one. Resolved ONCE here (see
    /// [`gateway_reply_wait_duration`]) instead of re-read from the
    /// environment on every turn; tests set it with
    /// [`Gateway::set_reply_wait`].
    reply_wait: std::time::Duration,
    /// Hot-reloaded view of `~/.patele/config.yaml` (re-parsed only on mtime
    /// change; pull-based, no watcher). `Some` once the daemon calls
    /// [`Gateway::enable_project_creation`]; lets `/cd` resolve a project
    /// registered after daemon start without a restart — config.yaml is the
    /// source of truth, `projects` is just a cache. `None` in unit tests.
    config: Option<HotConfig<PateleConfig>>,
    /// Incremental progress reader shared with the web application state.
    progress_projection: Option<Arc<crate::progress_projection::ProgressProjection>>,
    /// Signal to the daemon's IM-reload task that `credentials.json` changed
    /// and the credential-driven channel listeners should be rebuilt in place
    /// (no daemon restart, no agent-session restart). Wired by the daemon via
    /// [`Gateway::set_im_reload_trigger`]; `None` on the standalone / test path
    /// (where there is no reload task), so [`Gateway::request_im_reload`] is a
    /// safe no-op that returns `false`.
    im_reload_tx: Option<tokio::sync::mpsc::Sender<()>>,
    /// v0.8.x (concurrency review §4.1 P1) — per-chat spawn single-flight for
    /// the inbound hot path (see [`SpawnClaims`]); deliberately its own lock,
    /// never held under the gateway's own mutex for longer than a map lookup.
    spawn_claims: Arc<SpawnClaims>,
    /// The `(sid, secret)` authority behind every managed session's tool face
    /// — see [`crate::principals`]. Separate from `sessions` because a
    /// principal has to work BEFORE its session is live (the vendor uses it
    /// during spawn) and has to be verifiable WITHOUT this gateway's lock (the
    /// vendor's `/mcp` call happens while a spawn path may be holding it).
    principals: Arc<crate::principals::SessionPrincipals>,
    /// v0.8.24 Track D — optional satellite agent proxy for remote-host
    /// stdio spawn. `None` ⇒ production [`crate::remote_host::HttpRemoteHostProxy`].
    remote_host_proxy: Option<std::sync::Arc<dyn crate::remote_host::RemoteHostProxy>>,
    /// Optional programmatic snapshot for the local vendor-availability
    /// preflight. Production leaves this `None` and runs the cached live probe;
    /// deterministic lib tests inject the stub adapters' declared availability
    /// without mutating process environment or depending on `PATH`.
    local_vendor_availability_override: Option<Vec<patele_core::VendorAvailability>>,
    /// v0.9.0 W2 (F2/F7) — in-memory mirror of the durable delegation requests
    /// (`child_sid → mirror`). The SoT is each child's
    /// `<project>/.patele/chat/<child_sid>/delegation.json`; this mirror keeps
    /// the completion-notification hot path (checked on every watched child
    /// turn) off the filesystem. Rebuilt from disk by the startup reconcile.
    delegations: std::collections::HashMap<String, DelegationMirror>,
    /// Lock-independent hot-path filter for pump chatter. It mirrors the keys
    /// of `delegations`; notifier drops unwatched/non-boundary signals without
    /// ever joining the gateway mutex queue.
    delegation_watch_set: Arc<std::sync::RwLock<HashSet<String>>>,
    /// v0.9.0 W2 (F7) — idempotency cache for `agent` (per-project
    /// `key → response body`). In-memory only (honest: a daemon restart forgets
    /// keys); within one lifetime a replay returns the original body + zero
    /// side effects.
    spawn_idem: crate::delegation::IdemCache,
    /// v0.9.0 W2 (F7) — idempotency cache for `agent` (per-child
    /// `key → response body`). Same honest in-memory scope as `spawn_idem`.
    dispatch_idem: crate::delegation::IdemCache,
    /// v0.9.0 W2 (F2) — sender the detached event pumps use to signal a
    /// completed child turn to the delegation notifier task (which owns a
    /// gateway handle and delivers the completion notification off the pump).
    /// `None` until [`Gateway::set_delegation_notifier_tx`] wires it.
    delegation_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::delegation::DelegationPulse>>,
    /// v0.9.0 W2 (F5) — optional programmatic override of the delegation
    /// guardrail posture. `None` (production) → read `config.yaml` (else
    /// defaults). Set by [`Gateway::set_delegation_config`] (tests use it to
    /// exercise the guardrails without spawning up-to-the-limit sessions).
    delegation_config_override: Option<patele_core::DelegationConfig>,
    /// v0.9.2 — optional programmatic capacity override. Production reads the
    /// hot config; deterministic gateway tests use this to exercise a tiny cap.
    sessions_config_override: Option<patele_core::SessionsConfig>,
    /// How often a paneless pump mirrors its mid-turn liveness heartbeat.
    /// Defaults to [`TURN_HEARTBEAT_INTERVAL`]; tests shrink it.
    turn_heartbeat_interval: std::time::Duration,
    /// How long a [`patele_harness::TurnContinuation::Replay`] boundary is
    /// held before it is delivered as the answer — see [`REPLAY_GRACE`].
    replay_grace: std::time::Duration,
}

#[derive(Debug, Clone)]
struct ScheduledEntry {
    project_dir: PathBuf,
    item: crate::scheduled::ScheduledItem,
}

/// v0.9.0 W2 (F2/F7) — in-memory mirror of one child's durable delegation
/// watch, for the hot completion-notification path (avoids a filesystem read
/// per completed child turn). The durable SoT is the child's
/// `delegation.json`; this is rebuilt from it on startup and updated in
/// lockstep with every durable write.
#[derive(Debug, Clone)]
struct DelegationMirror {
    generation: u64,
    /// Project slug hosting the child's `delegation.json` + `turns.jsonl`.
    slug: String,
    /// Project dir hosting the child's `delegation.json` + `turns.jsonl`.
    project_dir: PathBuf,
    /// Every request this child holds — the in-memory twin of its durable
    /// `delegation.json`. A child has MANY (issue #201); each carries its own
    /// parent, notify mode, title and execution-turn binding, so a boundary
    /// resolves exactly the requests bound to it and nothing else.
    store: patele_harness::DelegationRequests,
    /// `request_id → deadline` of a dispatcher BLOCKING inline on that exact
    /// request (`agent{wait}`). While it is live the notifier hands that
    /// request's completion to the waiter instead of pushing a notification
    /// turn — but only THAT request's: a parent blocked on B still gets pushed
    /// A's answer, because it is not holding it (issue #201).
    request_waits: HashMap<String, Instant>,
    /// `parent_sid → deadline` of a reader blocking on this child's next
    /// boundary (`agent_read{sid,wait}`), which holds whatever that boundary
    /// answered for it.
    read_waits: HashMap<String, Instant>,
    /// Boundaries this PROCESS is delivering right now — the in-memory twin of
    /// the durable `delivering` list. The durable one says "a delivery is
    /// owed"; this one says "and it is already running here", which is what
    /// makes delivery at-most-once within a life while staying at-least-once
    /// across a crash. Empty on startup by construction, so a marker reloaded
    /// from disk is always a previous life's and always gets redelivered.
    delivering_now: HashSet<String>,
    /// Requests whose completion was handed to a blocked waiter instead of
    /// notified. The mark is what lets a waiter whose deadline expired in the
    /// same instant still report the answer — without it that razor-thin race
    /// drops the completion entirely.
    suppressed: HashSet<String>,
    /// `exec_turn_id → boundary` of turns the adapter marked
    /// [`patele_harness::TurnContinuation::Replay`]: an injected line MAY be
    /// re-run, so the boundary is held rather than delivered. A continuation
    /// turn opening on that id removes it (the requests followed their work);
    /// the replay-grace timer finding it still here delivers it as the answer.
    /// In-memory only: a restart's reconcile settles by construction, and a
    /// release clears it before settling the same way.
    provisional: HashMap<String, crate::delegation::DelegationSignal>,
}

impl DelegationMirror {
    /// Is a parent currently holding this request's answer inline?
    fn wait_claimed(&self, request: &patele_harness::DelegationRequest) -> bool {
        let now = Instant::now();
        self.request_waits
            .get(&request.request_id)
            .is_some_and(|until| now <= *until)
            || self
                .read_waits
                .get(&request.parent_sid)
                .is_some_and(|until| now <= *until)
    }

    /// Outstanding requests for a child, newest last — what `agent_read` shows
    /// and what a notification's `remaining_queued` counts.
    fn outstanding_count(&self) -> usize {
        self.store.outstanding().count()
    }
}

/// The single-flight claim over ONE child's delegation requests — its
/// in-memory `DelegationMirror` and its durable `delegation.json` alike.
///
/// Holding it is the precondition of every mutation, and this type is how that
/// is enforced: a mutator takes `&DelegationStoreClaim` and reads the child sid
/// off it, so no signature exists that lets a caller mutate a child it has not
/// claimed. Two `agent` calls on one busy child used to interleave their
/// accept/bind pairs and the loser's binding vanished (issue #201 R3), and two
/// `atomic_write_durable` calls on one path even raced their shared `.tmp` file
/// into an ENOENT rename.
///
/// It is also the handover between the dispatch path and the notifier: a
/// dispatcher holds it from accept through submit to bind, so a boundary that
/// lands the microsecond after the vendor was written to waits for the binding
/// instead of finding the request still `Accepted` and resolving nothing.
///
/// LOCK ORDER: acquired strictly BEFORE the gateway lock (`SpawnClaims`).
pub struct DelegationStoreClaim {
    child_sid: String,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

/// The ONE way this crate writes `delegation.json`.
///
/// The seal is the type: `patele_harness`'s write functions demand a
/// `DelegationStoreGuard`, the only implementor is this module's private
/// ticket, and the ticket is only mintable in here from a live
/// [`DelegationStoreClaim`]. Nothing outside can reach the file — not by
/// forgetting the claim, and not by taking a shortcut around the mirror.
mod delegation_store_io {
    use super::DelegationStoreClaim;
    use std::path::Path;

    /// A `'static` witness of a held claim, for a durable write that runs on
    /// the blocking pool while the claim stays held on the caller's task. True
    /// exactly as long as that caller keeps holding it across the `await`.
    ///
    /// `DelegationWriteGuard` is a SEALED type: no crate can implement the
    /// write guard itself, and this function is the only place in patele that
    /// mints one.
    fn ticket(claim: &DelegationStoreClaim) -> patele_harness::DelegationWriteGuard {
        patele_harness::DelegationWriteGuard::for_child(claim.child_sid())
    }

    /// Write `store` to `claim`'s child, on the blocking pool.
    pub(super) async fn write(
        project_dir: &Path,
        claim: &DelegationStoreClaim,
        store: patele_harness::DelegationRequests,
    ) -> anyhow::Result<()> {
        let (dir, guard) = (project_dir.to_path_buf(), ticket(claim));
        tokio::task::spawn_blocking(move || {
            patele_harness::persist_delegation_requests(&dir, &guard, &store)
        })
        .await
        .map_err(|error| anyhow::anyhow!("delegation write task failed: {error}"))?
    }

    /// The same write, on the caller's thread — for a `&mut Gateway` path that
    /// cannot await, and for seeding a store the mirror does not hold yet.
    /// Every such caller is a test helper; production writes are async.
    #[cfg(test)]
    pub(super) fn write_blocking(
        project_dir: &Path,
        claim: &DelegationStoreClaim,
        store: &patele_harness::DelegationRequests,
    ) -> anyhow::Result<()> {
        patele_harness::persist_delegation_requests(project_dir, &ticket(claim), store)
    }

    /// Delete it off the caller's thread.
    pub(super) async fn remove(project_dir: &Path, claim: &DelegationStoreClaim) {
        let (dir, guard) = (project_dir.to_path_buf(), ticket(claim));
        let _ = tokio::task::spawn_blocking(move || {
            patele_harness::delete_delegation_requests(&dir, &guard)
        })
        .await;
    }
}

impl DelegationStoreClaim {
    /// The child whose requests this claim covers — the only sid its holder
    /// may mutate.
    pub fn child_sid(&self) -> &str {
        &self.child_sid
    }

    /// A claim for a test that already holds `&mut Gateway`. That borrow IS the
    /// exclusion the real claim buys; this only satisfies the type, so a test
    /// helper cannot become a way for production code to mutate unclaimed.
    #[cfg(test)]
    pub(crate) fn for_test(child_sid: &str) -> Self {
        Self {
            child_sid: child_sid.to_string(),
            _guard: Arc::new(tokio::sync::Mutex::new(()))
                .try_lock_owned()
                .expect("a fresh mutex is free"),
        }
    }
}

#[derive(Debug, Clone)]
struct DelegationSpawnReservation {
    project: String,
    parent_sid: String,
}

#[derive(Clone)]
struct DelegationProgressEmitter {
    progress_root: Option<PatelePaths>,
    event_sink: Option<GatewayEventSink>,
    events_broadcast: tokio::sync::broadcast::Sender<GatewayEvent>,
}

#[derive(Clone)]
struct DelegationProgressRecord {
    slug: String,
    event: String,
    parent_sid: String,
    child_sid: String,
    vendor: AgentVendor,
    host: String,
    turn: Option<String>,
    title: Option<String>,
    reason: Option<String>,
}

/// One resolved request, and whether a notification carries it.
struct DelegationDelivery {
    request: patele_harness::DelegationRequest,
    /// `false` = `notify:off`, or a parent already blocking on this exact
    /// request inline (it is about to hold the answer; a pushed copy would
    /// cost it a whole extra turn of context).
    notified: bool,
}

/// The ONE completion turn a parent receives for a boundary: the turn's answer
/// once, naming every request of that parent it settles. A turn has one
/// answer however many lines were steered into it, so it is told once
/// (F-GOV-233: sixteen steers into one turn came back as sixteen identical
/// notifications).
struct ParentNotification {
    parent_sid: String,
    request_ids: Vec<String>,
    text: String,
}

struct DelegationDeliveryPlan {
    signal: crate::delegation::DelegationSignal,
    generation: u64,
    /// The boundary this plan claimed — released or finished by its commit.
    dedup_key: String,
    slug: String,
    /// Every request this boundary resolves — each with its OWN parent, notify
    /// mode and title. A turn can answer several (injected steers share one).
    deliveries: Vec<DelegationDelivery>,
    /// What is actually sent: one turn per parent that is owed one.
    notifications: Vec<ParentNotification>,
    emitter: DelegationProgressEmitter,
}

/// What `agent_read{sid}` publishes about one outstanding request. The four
/// delivery facts are separate fields and anything patele cannot observe says
/// `unknown` rather than guessing a `false` (issue #201).
fn delegation_request_row(
    request: &patele_harness::DelegationRequest,
    held: &RetainedLines,
) -> serde_json::Value {
    use patele_harness::RequestState;
    let mut row = serde_json::Map::new();
    row.insert("request_id".into(), serde_json::json!(request.request_id));
    row.insert("parent_sid".into(), serde_json::json!(request.parent_sid));
    // A binding that never reached disk is not a lifecycle state, it is the
    // absence of one: this process may still resolve the request, and no other
    // ever will. Say `unknown` rather than a `queued` the next life cannot keep.
    match request.bind_error.as_deref() {
        Some(error) => {
            row.insert("state".into(), serde_json::json!("unknown"));
            row.insert("error".into(), serde_json::json!(error));
        }
        None => {
            row.insert("state".into(), serde_json::json!(request.state.as_str()));
        }
    }
    row.insert("notify".into(), serde_json::json!(request.notify.as_str()));
    if let Some(title) = request.title.as_deref() {
        row.insert("title".into(), serde_json::json!(title));
    }
    if let Some(position) = request.queue_position {
        row.insert("queue_position".into(), serde_json::json!(position));
    }
    if let Some(turn_id) = request.turn_id.as_deref() {
        row.insert("turn_id".into(), serde_json::json!(turn_id));
    }
    if let Some(answered) = request.answered_turn.as_deref() {
        row.insert("answered_turn".into(), serde_json::json!(answered));
    }
    // Boundaries this request rode through without being settled — a vendor
    // that wakes its own model ends several turns on one task. Present only
    // when it happened, so an ordinary one-turn request reads exactly as before
    // (GitHub #198/#199).
    if !request.progress.is_empty() {
        row.insert(
            "progress".into(),
            serde_json::json!(request
                .progress
                .iter()
                .map(|step| serde_json::json!({
                    "turn_id": step.exec_turn_id,
                    "at": step.at,
                }))
                .collect::<Vec<_>>()),
        );
    }
    row.insert("created_at".into(), serde_json::json!(request.created_at));
    // The file still holding this task's line, when one provably is. A released
    // session is NOT a stopped one: its queue files are on disk and replay on
    // the next resume, so a reader must be able to see that its task is waiting
    // rather than lost (issue #197 E).
    if let Some(file) = held.holding(request) {
        row.insert("retained_in".into(), serde_json::json!(file));
    }
    let unknown = serde_json::json!("unknown");
    // accepted: patele has it durably. Always true — the row exists.
    // queued: patele/the adapter is still holding it back.
    // written: the bytes reached the harness (NOT that the model read them).
    // executing: a turn carrying it was observed to open.
    let (written, executing) = match request.state {
        _ if request.bind_error.is_some() => (unknown.clone(), unknown.clone()),
        RequestState::Accepted => (unknown.clone(), unknown.clone()),
        RequestState::Queued => (serde_json::json!(false), serde_json::json!(false)),
        RequestState::Submitted => (serde_json::json!(true), unknown.clone()),
        RequestState::Undelivered => (serde_json::json!(false), serde_json::json!(false)),
        _ => (serde_json::json!(true), serde_json::json!(true)),
    };
    row.insert(
        "delivery".into(),
        serde_json::json!({
            "accepted": true,
            "queued": request.state == RequestState::Queued,
            "written": written,
            "executing": executing,
        }),
    );
    serde_json::Value::Object(row)
}

/// The `outcome` word an interrupted turn's row carries. One constant, because
/// the writer and every reader that must NOT treat it as a completion (the
/// restart reconcile above all) have to agree on it exactly.
pub const INTERRUPTED_OUTCOME: &str = "interrupted";

/// The resume contract an explicit stop reports, verbatim: the retained lines
/// are reloaded by the next `start_thread` of this sid and flushed after that
/// life's FIRST `result` — the message that triggered the resume runs first, as
/// its own turn, and what was parked follows in order. Stated rather than
/// implied, because a parent that does not know it will either re-send the
/// instruction or assume it was dropped (issue #197 E).
pub const RESUME_POLICY_REPLAY_AFTER_FIRST_RESULT: &str = "replay_after_first_result";

/// patele is holding the bytes: the vendor was never given them.
pub const DELIVERY_UNDELIVERED: &str = "undelivered";
/// The bytes reached the harness and nothing was ever observed running them.
pub const DELIVERY_UNCONFIRMED: &str = "unconfirmed";

/// The resolved half of an IM `/stop`: who to stop, or why not.
enum StopCommandPlan {
    Stop { sid: String, was_detached: bool },
    Refuse(String),
}

/// The IM reply for one `/stop`. It says what the stop cost, in the same
/// vocabulary `agent_stop` answers in: a write that failed is never reported as
/// a success, and a retained line is named rather than left to be guessed at
/// (issue #197 E).
fn stop_command_receipt(sid: &str, was_detached: bool, outcome: &StopOutcome) -> String {
    let mut line = if was_detached {
        format!("stopped session {sid} (its body from before the restart was ended)")
    } else {
        format!("stopped session {sid}")
    };
    if let Some(cut) = outcome.interrupted.as_ref() {
        line.push_str(&format!(
            "\n· cut a turn in flight ({}); it is in the transcript as {}",
            cut.reason.as_str(),
            cut.row_turn_id
        ));
    }
    let retained = outcome
        .undelivered
        .iter()
        .filter(|request| request.retained_in.is_some())
        .count()
        + outcome.retained_unattributed;
    if retained > 0 {
        line.push_str(&format!(
            "\n· {retained} undelivered line(s) kept; they replay after the first answer of the \
             next life of {sid}"
        ));
    }
    if let Some(error) = outcome.settle_error.as_deref() {
        line.push_str(&format!(
            "\n· ⚠ the record of that could not be written: {error}"
        ));
    }
    line
}

/// Every queue file that could still be holding one session's undelivered
/// lines, read together so one answer serves the stop receipt and
/// `agent_read`'s request rows alike.
#[derive(Debug, Clone, Default)]
struct RetainedLines {
    /// patele's own FIFO ahead of the vendor, keyed by REQUEST id.
    pending: crate::pending_turns::RetainedPending,
}

impl RetainedLines {
    /// The file still holding this request's line, or `None` when nothing
    /// provably is.
    fn holding(&self, request: &patele_harness::DelegationRequest) -> Option<&'static str> {
        self.pending
            .holds(&request.request_id)
            .then_some(crate::pending_turns::PENDING_TURNS_FILE)
    }

    /// Whether the bytes of this request's line ever left patele. When
    /// patele's own queue no longer holds it, the bytes were handed to the
    /// vendor process — whether it ran them is unknowable from here, so the
    /// honest answer is the UNCONFIRMED side of [`delivery_word`], never a
    /// claimed "undelivered".
    fn was_written(&self, request: &patele_harness::DelegationRequest) -> bool {
        !self.pending.holds(&request.request_id)
    }
}

/// "patele never handed it over" vs "the bytes went out and nothing was ever
/// seen running them" — a stdin flush is not proof the model read anything, so
/// the second one stays UNCONFIRMED forever.
fn delivery_word(
    request: &patele_harness::DelegationRequest,
    held: &RetainedLines,
) -> &'static str {
    if held.was_written(request) {
        DELIVERY_UNCONFIRMED
    } else {
        DELIVERY_UNDELIVERED
    }
}

/// The turn an explicit stop is about to cut, captured while the adapter can
/// still answer for it.
struct CutTurn {
    exec_turn_id: String,
    partial: Option<patele_harness::PartialNarration>,
}
/// The completed turns of a child whose process is GONE that still answer an
/// outstanding request — one signal per execution turn a request is bound to.
/// Shared by the startup reconcile (the process died with the previous daemon)
/// and the release path (patele just closed it): in both, nothing can continue
/// a held-open boundary any more, so the last row of each bound turn is the
/// answer. Rows nobody's request is bound to produce no signal at all.
fn stranded_boundary_signals(
    child_sid: &str,
    store: &patele_harness::DelegationRequests,
    all_turns: &[patele_harness::execution::turns_mirror::TurnRecord],
    vendor: AgentVendor,
    host: &str,
) -> Vec<crate::delegation::DelegationSignal> {
    let mut pending = Vec::new();
    let missed: Vec<_> = all_turns
        .iter()
        .filter(|t| {
            // A turn an explicit stop cut short is NOT a completion,
            // however much narration its record carries: nobody
            // answered anything, and promoting the record into a
            // `done` notification would report a task as finished
            // because it was killed (issue #197 E). The request
            // bound to it is already terminal, so this is the second
            // of two independent guards — the row itself says no.
            // A row with no text still ends its turn when it carries the
            // turn's status: the closing row of a turn that said nothing
            // (F-GOV-233) or whose text went out mid-turn (#209).
            t.outcome.as_deref() != Some(INTERRUPTED_OUTCOME)
                && (!t.assistant.is_empty() || t.status.is_some())
                && !store.notified_turns.iter().any(|n| n == &t.turn_id)
        })
        .cloned()
        .collect();
    // ONE signal per EXECUTION turn an outstanding request is
    // bound to — never one folded signal for the whole backlog.
    // A daemon that missed three turns owes three parents three
    // different answers, and a boundary resolves only what is
    // bound to it, so folding them would strand every request but
    // the last (issue #201). Turns nobody's request is bound to
    // produce no signal at all: they can resolve nothing, and
    // inventing a resolution off them is the mis-attribution this
    // design removes.
    //
    // Within one execution turn the rows still fold into ONE answer
    // (every row, in order — #192/#209; earlier ones also counted as
    // interim notes): after a
    // restart the child is idle by construction — its process died
    // with the daemon — so the "task finished / child idle" shape
    // is the honest one, and a chatty child cannot flood its
    // parent with a backlog replay.
    // Only bindings this daemon can stand behind produce a
    // signal. One it could not prove resolves nothing and waits,
    // rather than answering with a turn that did not answer it.
    let bound: std::collections::HashSet<String> = store
        .outstanding()
        .filter(|request| request.bind_error.is_none())
        .filter_map(|request| request.turn_id.clone())
        .collect();
    let mut groups: Vec<(String, Vec<_>)> = Vec::new();
    for turn in &missed {
        let Some(exec) = turn.exec_turn_id.clone().filter(|e| bound.contains(e)) else {
            continue;
        };
        match groups.iter_mut().find(|(id, _)| id == &exec) {
            Some((_, rows)) => rows.push(turn.clone()),
            None => groups.push((exec, vec![turn.clone()])),
        }
    }
    for (exec_turn_id, rows) in groups {
        let last = rows.last().expect("a group holds at least one row");
        // The turn's answer is every row it wrote, not its last piece (#209),
        // with the status its closing row carries — the same answer the live
        // boundary and `agent{wait}` report (a failed turn is its failure row).
        let answer = crate::delegation::turn_answer_record(all_turns, last);
        pending.push(crate::delegation::DelegationSignal {
            child_sid: child_sid.to_string(),
            turn_id: last.turn_id.clone(),
            exec_turn_id: Some(exec_turn_id),
            tail: answer.assistant.clone(),
            vendor,
            host: host.to_string(),
            boundary: true,
            // Settled by construction: the child's process is gone
            // (it died with the previous daemon, or was just
            // released), so whatever background work or replay it
            // was holding died too and nothing will wake it. The
            // request's own `progress` trail still says which of its
            // boundaries settled nothing while it lived.
            continuation: patele_harness::TurnContinuation::Settled,
            // Reconcile may race the live notifier at startup. A
            // durable failed turn must retain the same explicit
            // vendor-error outcome as its live boundary signal;
            // whichever delivery wins the dedup race is then
            // semantically identical.
            vendor_error: last.outcome.as_deref() == Some("failed")
                || last.error_kind.is_some()
                || last.error.is_some(),
            interim_notes: rows.len().saturating_sub(1),
            covered_turns: rows.iter().map(|t| t.turn_id.clone()).collect(),
            context_pct: crate::delegation::context_pct(answer.status.as_ref()),
            turn: answer
                .status
                .as_ref()
                .map(|status| status.turn)
                .unwrap_or_default(),
            error_kind: last.error_kind.clone(),
            conclusion: answer.conclusion.clone(),
        });
    }
    pending
}

/// Rebuild each outstanding request's binding from the TRANSCRIPT before a
/// restart delivers anything (GitHub #198/#199).
///
/// A vendor that wakes its own model answers one dispatched task across
/// several turns, and the request is moved onto each new one as it opens. That
/// move is a write to `delegation.json`; the turn itself is a write to
/// `turns.jsonl`. If the daemon died between them — or the move simply could
/// not be persisted — the record still points at an INTERMEDIATE turn while a
/// later one is already on disk, and a reconcile that trusted the record would
/// hand the parent a checkpoint and never mention the turn that answered.
///
/// So the chain is walked from the rows, which carry the edge
/// ([`TurnRecord::continues_exec_turn`]): follow it forward from whatever the
/// request is bound to and rebind to the LAST recorded turn of the chain.
///
/// What cannot be proven is not guessed. A fork (two rows continuing one turn,
/// which nothing should produce) or a cycle marks the request so every surface
/// reads it `unknown`; those requests stay outstanding and notify nobody. A
/// request whose bound turn its own `progress` trail says it rode THROUGH,
/// with nothing later recorded, is NOT such a case: the process that could
/// have continued it is gone (this runs only at reconcile and at release), so
/// that boundary is its answer — see the note at the end of the walk.
///
/// Pure, and re-derived from the transcript on every start, so nothing has to
/// be persisted for it to be correct in the next life.
fn repair_continuation_bindings(
    store: &mut patele_harness::DelegationRequests,
    rows: &[patele_harness::execution::turns_mirror::TurnRecord],
) {
    let mut successors: HashMap<&str, HashSet<&str>> = HashMap::new();
    for row in rows {
        let (Some(from), Some(to)) = (
            row.continues_exec_turn.as_deref(),
            row.exec_turn_id.as_deref(),
        ) else {
            continue;
        };
        if from != to {
            successors.entry(from).or_default().insert(to);
        }
    }
    for request in store.requests.iter_mut() {
        if request.state.is_terminal() {
            continue;
        }
        let Some(bound) = request.turn_id.clone() else {
            continue;
        };
        let mut head = bound.clone();
        let mut walked: HashSet<String> = HashSet::from([head.clone()]);
        let mut ambiguous: Option<String> = None;
        while let Some(next) = successors.get(head.as_str()) {
            if next.len() > 1 {
                ambiguous = Some(format!(
                    "{} recorded turns continue {head}; this daemon cannot say which one answers",
                    next.len()
                ));
                break;
            }
            let next = next
                .iter()
                .next()
                .copied()
                .expect("a non-empty successor set");
            if !walked.insert(next.to_string()) {
                ambiguous = Some(format!(
                    "the recorded turn chain from {bound} loops at {next}"
                ));
                break;
            }
            head = next.to_string();
        }
        if let Some(reason) = ambiguous {
            request.bind_error = Some(reason);
            continue;
        }
        if head != bound {
            request.turn_id = Some(head);
        }
        // A bound turn the request's own `progress` trail says it merely rode
        // THROUGH, with nothing later recorded, is deliberately left bound.
        // This function runs only when the child's process is gone (a restart
        // reconcile, a release), and a gone process continues nothing: the
        // background task that would have woken it died with it, the injected
        // line it might have replayed will never be replayed. That boundary is
        // therefore the last word on the request, and its row is delivered as
        // the answer. Marking it `unknown` instead — as this once did — kept
        // the request outstanding forever and woke nobody: excore s1190
        // (2026-09-20) held its final report under exactly this shape for
        // seven hours, through an idle release, until a human typed to it.
    }
}

/// The lock-held half of an in-flight read: a live session with a turn
/// running, plus the cheap clones the adapter call needs. Everything expensive
/// happens after the guard is dropped (see `Gateway::in_flight_turn_shared`).
struct InFlightProbe {
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    thread: patele_harness::ThreadHandle,
    watched_turn: Option<String>,
}

/// Assemble the read from what the adapter answered. One place, so the three
/// narration words mean the same thing wherever they are read.
fn in_flight_turn_from(
    exec_turn_id: String,
    partial: Option<&patele_harness::PartialNarration>,
    requests: Vec<String>,
) -> InFlightTurn {
    let (narration, text, omitted_chars) = match partial {
        // The adapter could not be asked: the narration is UNKNOWN, which is
        // not the same fact as a turn that has said nothing.
        None => (InterruptedNarration::Unknown, String::new(), 0),
        Some(partial) if partial.text.trim().is_empty() => {
            (InterruptedNarration::Empty, String::new(), 0)
        }
        Some(partial) => (
            InterruptedNarration::Recorded,
            partial.text.clone(),
            partial.omitted_chars,
        ),
    };
    InFlightTurn {
        exec_turn_id,
        narration,
        text,
        omitted_chars,
        requests,
    }
}

/// A turn IN FLIGHT, as a read surface reports it (GitHub #197 G).
///
/// The same capture an explicit stop makes, minus the stop: `agent_read{sid}`
/// answers with it so a parent can see what a working child is doing without
/// stopping it to find out, and without tailing its private `turns.jsonl`.
/// A partial is never a completion — it settles nothing, resolves no request
/// and disarms no notification.
#[derive(Debug, Clone)]
pub struct InFlightTurn {
    /// The EXECUTION turn id, which is what a request is bound to.
    pub exec_turn_id: String,
    /// How much of the narration the adapter could report.
    pub narration: InterruptedNarration,
    /// The narration tail (empty unless `narration` is `Recorded`).
    pub text: String,
    /// Characters dropped from the head to keep the excerpt bounded.
    pub omitted_chars: usize,
    /// The outstanding requests bound to THIS turn, in acceptance order —
    /// whose tasks the turn is answering. Never "the newest request": a turn
    /// answers what is bound to it or nothing (issue #201).
    pub requests: Vec<String>,
}

/// How much of a cut turn's narration the record could carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedNarration {
    /// The adapter reported text, and the record holds it (a bounded tail).
    Recorded,
    /// The turn genuinely had not said anything yet.
    Empty,
    /// This channel cannot report an in-flight turn's narration. NOT the same
    /// as silence, and never rendered as such.
    Unknown,
}

impl InterruptedNarration {
    /// Stable lowercase wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            InterruptedNarration::Recorded => "recorded",
            InterruptedNarration::Empty => "empty",
            InterruptedNarration::Unknown => "unknown",
        }
    }
}

/// The human-readable half of an interrupted row, in the same place the
/// `unobserved` recovery row puts its note.
fn interrupted_note(sid: &str, narration: InterruptedNarration, truncated: bool) -> String {
    let tail = match narration {
        InterruptedNarration::Recorded if truncated => {
            " The narration above is the tail of what it had said; earlier output is in the ledger."
        }
        InterruptedNarration::Recorded => "",
        InterruptedNarration::Empty => " It had not said anything yet.",
        InterruptedNarration::Unknown => {
            " What it had said is unknown: this channel cannot report an in-flight turn's narration."
        }
    };
    format!("{sid} was stopped while this turn was running.{tail}")
}

/// Why a turn stopped mid-flight. Both are cuts, and neither is a completion;
/// they differ in who decided (issue #197 E).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedReason {
    /// A person or an agent ran an explicit stop.
    Stopped,
    /// The body went away on its own — a crash, a vendor death, or a body that
    /// outlived a daemon and exited before patele could observe its turn end.
    BodyExited,
}

impl InterruptedReason {
    /// Stable lowercase wire token, and the row's `error_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            InterruptedReason::Stopped => "stopped",
            InterruptedReason::BodyExited => "body_exited",
        }
    }
}

/// The turn an explicit stop cut short, and the requests it was carrying.
#[derive(Debug, Clone)]
pub struct InterruptedTurn {
    /// Who ended it.
    pub reason: InterruptedReason,
    /// The adapter's execution turn that was cut.
    pub exec_turn_id: String,
    /// The `turns.jsonl` row id of the record — what
    /// `agent_read{sid,turn:<id>}` reads back.
    pub row_turn_id: String,
    /// How much of what it was saying the record could carry.
    pub narration: InterruptedNarration,
    /// The requests bound to that turn, now `interrupted`.
    pub request_ids: Vec<String>,
}

/// One request the child still owed when it was stopped.
#[derive(Debug, Clone)]
pub struct UndeliveredRequest {
    /// The request identity a completion would have named.
    pub request_id: String,
    /// Its own label, when the dispatcher gave it one.
    pub title: Option<String>,
    /// The request's lifecycle state AFTER the stop settled it.
    pub state: &'static str,
    /// [`DELIVERY_UNDELIVERED`] or [`DELIVERY_UNCONFIRMED`].
    pub delivery: &'static str,
    /// The file still holding this task's line, when one does — the request is
    /// then still outstanding and replays on the next resume. `None` = nothing
    /// is holding it and nothing will run it.
    pub retained_in: Option<&'static str>,
}

/// Everything an explicit stop cut short.
#[derive(Debug, Clone, Default)]
pub struct StopOutcome {
    /// The turn that was running, when one was.
    pub interrupted: Option<InterruptedTurn>,
    /// Every request the child still owed, minus the ones the cut turn was
    /// carrying (those are named by [`InterruptedTurn::request_ids`]).
    pub undelivered: Vec<UndeliveredRequest>,
    /// Queued lines patele is holding that carry NO request identity — a
    /// human's message waiting behind a body, a row written before the
    /// identity existed. Counted, never attributed: saying "your task is
    /// retained" off a row that might be somebody else's is a claim patele
    /// cannot prove (issue #197 E).
    pub retained_unattributed: usize,
    /// Why the settlement could not be made durable, when it could not. The
    /// process still stopped; what is missing is the record of it, so a caller
    /// reports `settled:false` rather than a success it did not get.
    pub settle_error: Option<String>,
}

impl StopOutcome {
    /// Whether anything is still held for a resume to replay.
    pub fn has_retained(&self) -> bool {
        self.retained_unattributed > 0
            || self
                .undelivered
                .iter()
                .any(|request| request.retained_in.is_some())
    }

    /// Record a settlement failure, keeping the FIRST one (the cause; anything
    /// after it is a consequence).
    fn note_settle_error(&mut self, error: String) {
        if self.settle_error.is_none() {
            self.settle_error = Some(error);
        }
    }
}

/// The durable half of a settlement: the in-memory mirror has been changed and
/// the file has not.
///
/// `#[must_use]`, because a settlement that only ever reached memory is exactly
/// the defect this type exists to prevent — the next daemon life would read a
/// request as still `executing` on a session whose process is gone. Every stop
/// path either persists it under a claim it holds
/// (`Gateway::persist_settlement_now`) or hands it to the writer that can
/// take one (`Gateway::flush_settlement_detached`); there is no third way to
/// discharge it.
#[must_use = "a settlement that never reaches disk is lost on the next daemon start"]
pub struct PendingSettlement {
    /// `None` when nothing was changed and there is nothing to write.
    write: Option<(String, PathBuf, patele_harness::DelegationRequests)>,
}

impl PendingSettlement {
    /// A settlement that changed nothing (a session with no requests, an
    /// unresolvable project). Discharging it is a no-op — but it still has to
    /// be discharged, so the shape of every stop path stays the same.
    fn nothing() -> Self {
        Self { write: None }
    }
}

/// What a submit actually did with one message — the facts a dispatcher needs
/// and could not see before (issue #201: every dispatch answered `pending`,
/// whether it had started running or was third in a queue).
pub struct TurnReceipt {
    /// The EXECUTION turn this message runs in (adapter-defined). For a queued
    /// message this is the turn its parked line WILL open.
    pub turn_id: String,
    /// What the adapter did. `None` for a `/command` directive and for text
    /// queued behind a detached body — neither reached a vendor turn.
    pub disposition: Option<TurnDisposition>,
    /// 1-based position when the adapter owns the queue and can see it.
    pub queue_position: Option<usize>,
    /// The text is waiting for a pre-restart body to exit, not for a vendor.
    pub queued_behind_body: bool,
    /// The adapter's completion fence, for a vendor whose turn can complete
    /// concurrently with the acknowledgement of the message that started it
    /// (acp's native interject, pi's rpc). Held until the caller has recorded
    /// everything it needs about this submission — for a dispatch that means
    /// until the delegation request is DURABLY bound to this turn, because a
    /// boundary that lands before the binding is on disk leaves an executed
    /// request unbindable for the rest of its life (issue #201). Dropping it
    /// lets the boundary through, so an ordinary submit releases it simply by
    /// dropping the receipt.
    completion_guard: Option<Box<dyn Send + Sync + 'static>>,
}

impl std::fmt::Debug for TurnReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnReceipt")
            .field("turn_id", &self.turn_id)
            .field("disposition", &self.disposition)
            .field("queue_position", &self.queue_position)
            .field("queued_behind_body", &self.queued_behind_body)
            .field("completion_fenced", &self.completion_guard.is_some())
            .finish()
    }
}

impl TurnReceipt {
    fn from_submission(submitted: &mut patele_harness::TurnSubmission) -> Self {
        Self {
            turn_id: submitted.turn_id.0.clone(),
            disposition: Some(submitted.disposition),
            queue_position: submitted.queue_position,
            queued_behind_body: false,
            completion_guard: submitted.take_completion_guard(),
        }
    }

    fn opaque(turn_id: String, queued_behind_body: bool) -> Self {
        Self {
            turn_id,
            disposition: None,
            queue_position: None,
            queued_behind_body,
            completion_guard: None,
        }
    }

    /// Let the vendor turn boundary through: everything this submission had to
    /// record is recorded.
    pub fn release_completion(&mut self) {
        self.completion_guard = None;
    }

    /// A receipt for a turn whose identity is already known — the shape a
    /// deterministic test hands the binder in place of a live adapter.
    #[cfg(test)]
    pub(crate) fn for_test(turn_id: &str, disposition: TurnDisposition) -> Self {
        Self {
            turn_id: turn_id.to_string(),
            disposition: Some(disposition),
            queue_position: None,
            queued_behind_body: false,
            completion_guard: None,
        }
    }

    /// The wire word for what happened: `started` / `injected` / `queued`.
    /// `queued` also covers a message held behind a detached body.
    pub fn status(&self) -> &'static str {
        if self.queued_behind_body {
            return "queued";
        }
        match self.disposition {
            Some(TurnDisposition::Started) => "started",
            Some(TurnDisposition::Injected) => "injected",
            Some(TurnDisposition::Queued) => "queued",
            None => "queued",
        }
    }
}

impl DelegationProgressEmitter {
    async fn append(&self, record: &DelegationProgressRecord) {
        if let Some(paths) = self.progress_root.clone() {
            let append = record.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let event = patele_harness::execution::progress_bridge::build_delegation_event(
                    &append.event,
                    &append.parent_sid,
                    &append.child_sid,
                    crate::delegation::vendor_key(append.vendor),
                    &append.host,
                    append.turn.as_deref(),
                    append.title.as_deref(),
                    append.reason.as_deref(),
                );
                patele_core::progress::append_event(&paths.progress_jsonl(&append.slug), &event)
            })
            .await;
        }
    }

    fn broadcast(&self, record: DelegationProgressRecord) {
        let relation = record
            .event
            .strip_prefix("delegation_")
            .unwrap_or(&record.event);
        let event = GatewayEvent {
            interim: false,
            id: format!(
                "delegation-{relation}-{}-{}-{}",
                record.parent_sid,
                record.child_sid,
                record.turn.as_deref().unwrap_or("")
            ),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: format!(
                "delegation {relation}: {} -> {}",
                record.parent_sid, record.child_sid
            ),
            kind: GatewayEventKind::Delegation {
                relation: relation.to_string(),
                parent_sid: record.parent_sid,
                child_sid: record.child_sid,
                title: record.title.filter(|title| !title.is_empty()),
                reason: record.reason.filter(|reason| !reason.is_empty()),
            },
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: None,
            slug: Some(record.slug),
        };
        if let Some(sink) = &self.event_sink {
            let _ = sink.send(event);
        } else {
            let _ = self.events_broadcast.send(event);
        }
    }

    async fn emit(&self, record: DelegationProgressRecord) {
        self.append(&record).await;
        self.broadcast(record);
    }
}

/// One structured step of session activity (v0.8.19). Carried by
/// [`GatewayEventKind::Activity`] alongside the folded `Progress` event: IM
/// ignores it (the folded status string still drives the status message),
/// the web chat renders it as activity cards. The `summary` is computed by
/// the SAME [`crate::progress`] helpers the IM fold uses, so the two
/// surfaces can never drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionActivity {
    /// What kind of step this is (tool call / thinking / file change …).
    pub kind: ActivityKind,
    /// Tool / category name; empty for [`ActivityKind::Thinking`].
    pub name: String,
    /// One-line human summary (the same preview `progress.rs` computes).
    pub summary: String,
    /// Lifecycle phase (started / completed / update) of this step.
    pub status: ActivityStatus,
    /// Adapter item id — lets the web dedup/merge a start↔complete pair.
    pub item_id: String,
    /// The step's id in `chat/<sid>/steps.jsonl` — what the web inspector
    /// fetches its full input / output / reasoning by. Unique across the
    /// session's life (item ids restart every turn); recorded once the step
    /// finishes, so a running step's id does not resolve yet.
    pub step_id: String,
}

/// The category of one [`SessionActivity`] step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A tool invocation (`ToolCall` item).
    ToolCall,
    /// A tool's result (reserved; not emitted on stream-json yet).
    ToolResult,
    /// Model reasoning / thinking (`Reasoning` item).
    Thinking,
    /// A file edit/write (`FileChange` item).
    FileChange,
    /// A web search (`WebSearch` item).
    WebSearch,
    /// A shell command execution (`CommandExecution` item).
    CommandExec,
}

/// Lifecycle of one [`SessionActivity`] step, mapped from the source
/// [`ThreadEvent`] variant (`ItemStarted`→`Started`, `ItemCompleted`→
/// `Completed`, `ItemUpdated`→`Update`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    /// The step has just started (`ItemStarted`).
    Started,
    /// The step has completed (`ItemCompleted`).
    Completed,
    /// The step was updated in place (`ItemUpdated`, e.g. streamed reasoning).
    Update,
}

/// How the daemon should deliver a [`GatewayEvent`] (V0.8.4 P1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GatewayEventKind {
    /// A delivered reply — a **new** message (P0-split, durable-ledgered,
    /// pings the user). Today's behavior.
    #[default]
    Answer,
    /// A live progress update — the daemon keeps **one editable status
    /// message per `status_key`** (sends the first, edits the rest),
    /// folding rapid steps into a single message. `done` finalizes and
    /// forgets the status. Progress bypasses the durable ledger (it is a
    /// delivery-layer UX, not state SoT).
    Progress {
        /// Correlates edits within one turn's status epoch.
        status_key: String,
        /// Final update — finalize + forget after delivering.
        done: bool,
    },
    /// Structured per-step activity (v0.8.19). Reuses the turn's Progress
    /// `status_key`. IM ignores it (the folded Progress event still drives
    /// the status message); web renders it as activity cards.
    Activity {
        /// The current progress epoch's `status_key` (`{sid}-{epoch}`), so
        /// the web can correlate an activity with its turn.
        status_key: String,
        /// The structured per-step activity payload the web renders.
        activity: SessionActivity,
    },
    /// The transient 👀 "received, processing" reaction on the inbound IM
    /// message that drove a turn. `on: true` adds it the moment the turn is
    /// dispatched (filling the silent time-to-first-token gap); `on: false`
    /// removes it the moment the turn's first event appears. **IM-only**: the
    /// daemon egress maps it to the channel's `add_reaction`/`remove_reaction`
    /// (default no-op for web/chat), and the web SSE drops it (a
    /// reaction has no web representation — web has its own UI). The
    /// `GatewayEvent` already carries `channel`/`chat_id`/`sid`; this only adds
    /// the inbound `message_id` to react to.
    Reaction {
        /// The inbound IM message id to react to (Telegram `message_id`, chat
        /// `om_…`). Channel-local; the daemon egress passes it verbatim to the
        /// provider.
        message_id: String,
        /// `true` = add the ack reaction; `false` = remove it.
        on: bool,
    },
    /// v0.9.0 W4 (F4) — a delegation lifecycle transition, broadcast for the
    /// web team view's global SSE (`GET /api/v1/agents/events`). **IM-only
    /// delivery ignores this** (no channel representation — mirrors
    /// `Activity`); `progress.jsonl`'s `delegation_*` events (schema owned by
    /// `progress_bridge`) remain the durable SoT, this is the live-fan-out
    /// twin emitted at the SAME call sites (see
    /// `Gateway::emit_delegation_progress`).
    Delegation {
        /// One of `spawned|dispatched|completed|notified|collected|stopped|
        /// denied` (the `delegation_*` progress-event suffix).
        relation: String,
        /// The dispatching/spawning session's sid.
        parent_sid: String,
        /// The delegated session's sid (empty for a pre-spawn `denied`, which
        /// has no child yet).
        child_sid: String,
        /// Optional dispatch/spawn label (ledger/display only — never a
        /// prompt).
        title: Option<String>,
        /// Present only for `denied` (`depth|children|delegated|cycle|budget`).
        reason: Option<String>,
    },
    /// v0.9.2 — a session lifecycle transition for live web surfaces. These
    /// frames are broadcast-only (no IM delivery); the durable state twin is
    /// whatever already persisted the change — a progress event
    /// (`session_evicted`) or `meta.json` itself (`renamed`).
    SessionLifecycle {
        /// Lifecycle state: `evicted` | `renamed`.
        state: String,
        /// Machine-readable cause: `capacity` (evicted) | `user` (renamed).
        reason: String,
    },
    /// A scheduled queue changed for this sid. Broadcast-only; web re-fetches
    /// the authoritative list instead of receiving queue contents over SSE.
    ScheduledChanged,
}

/// User-visible text emitted asynchronously from a harness event stream.
///
/// The daemon owns delivery: it maps `channel` to a live [`crate::transport::Channel`],
/// appends the durable outbound ledger row (answers only), and sends to
/// `chat_id`.
#[derive(Debug, Clone)]
pub struct GatewayEvent {
    /// Stable outbound id prefix used by the durable ledger.
    pub id: String,
    /// IM channel name (`telegram`, `ws`, ...).
    pub channel: String,
    /// Platform chat/recipient id.
    pub chat_id: String,
    /// Optional platform thread id.
    pub thread_ts: Option<String>,
    /// User-visible message content.
    pub content: String,
    /// Per-turn status snapshot carried by answer events.
    pub status: Option<patele_harness::TurnStatus>,
    /// An answer a structured turn delivered on its way, with that turn
    /// still running (#209). Said positively, never inferred: plenty of
    /// answers carry no `status` and end their exchange all the same (the
    /// terminal protocol's replies, slash-command replies, recovered
    /// answers), and a reader that took "no status" for "still running"
    /// kept those sessions busy forever.
    pub interim: bool,
    /// Answer (new message) vs. live progress (edited status message).
    pub kind: GatewayEventKind,
    /// Outbound file attachments (V0.8.4 P2b — `chat_send_file`). Empty
    /// for normal text answers / progress updates.
    pub attachments: Vec<crate::transport::OutboundFile>,
    /// Selectable options to render as buttons / chips (v0.8.5 D3). Empty
    /// for ordinary answers; non-empty when an adapter `NeedsChoice` (or a
    /// D6 hook prompt, W2) is delivered asynchronously.
    pub options: Vec<crate::transport::MessageOption>,
    /// Originating gateway session id (`s{n}`), when the event came from a
    /// tracked session's event pump / turn watchdog (V0.8.6 W5b). This is
    /// the **SSE filter key**: a per-session web SSE handler keeps only the
    /// events whose `sid` matches the session it is streaming. `None` for
    /// events not tied to a session (e.g. the D6 `interaction/ask` hook
    /// prompt). A web-bound `chat_send_file` is server-resolved to its caller
    /// sid; IM-only file delivery keeps this unset.
    /// The IM delivery path ignores `sid` entirely — it routes by `channel`
    /// + `chat_id` as before — so this is additive.
    pub sid: Option<String>,
    /// v0.9.0 W4 (F4) — project slug owning this event, when known. The ACL
    /// key for the team view's global SSE (`GET /api/v1/agents/events`): a
    /// tenant only sees frames whose `slug` is one of their visible
    /// projects; a frame with no `slug` is dropped for a tenant (fail-closed)
    /// and shown only to an admin. Populated for delegation events (the
    /// project the delegation lives in) and the ordinary per-session events
    /// where the emitting session's project is cheaply known; `None`
    /// elsewhere (additive field, never blocks IM delivery which ignores it).
    pub slug: Option<String>,
}

/// The gateway's emit endpoint (V0.8.6 — fix #2). Every [`GatewayEvent`] the
/// gateway produces (pump answers + progress, turn-timeout watchdog, choice
/// prompts) is sent through this, which **tees** to two consumers:
///
/// 1. the daemon's mpsc consumer (`event_sink`) — the IM/web delivery path,
///    routed by `channel` + `chat_id`, unchanged; and
/// 2. a broadcast fan-out — for per-session web SSE, filtered by `sid`.
///
/// Send semantics follow the mpsc: [`send`](Self::send) returns `false` only
/// when the mpsc receiver is gone (the daemon exited → the pump should stop),
/// matching the prior raw-`UnboundedSender` `is_err()`/`is_ok()` checks. A
/// broadcast send with no live receivers is the normal case and is ignored.
#[derive(Clone)]
struct GatewayEventSink {
    /// The IM/web delivery channel (the historical sink).
    mpsc: tokio::sync::mpsc::UnboundedSender<GatewayEvent>,
    /// Fan-out for per-session SSE subscribers.
    broadcast: tokio::sync::broadcast::Sender<GatewayEvent>,
    /// The gateway's [`Gateway::close_event_delivery`] flag.
    closing: Arc<std::sync::atomic::AtomicBool>,
}

impl GatewayEventSink {
    /// Tee one event to the mpsc delivery path **and** the broadcast fan-out.
    /// Returns `true` while the mpsc is live; `false` once it is closed (the
    /// pump's stop signal). The broadcast leg never affects the return — a
    /// lagging/absent SSE subscriber must not stop IM delivery.
    fn send(&self, event: GatewayEvent) -> bool {
        // Broadcast first (cheap clone); a `SendError` here just means no SSE
        // subscriber is attached, which is normal.
        let _ = self.broadcast.send(event.clone());
        self.deliver(event)
    }

    /// Send a delivery-only event to the daemon egress without publishing it
    /// to either web SSE ring. Async web-answer IM mirrors use this path: the
    /// original sid-keyed Answer already feeds SSE, while the duplicate is a
    /// phone notification only.
    fn send_delivery_only(&self, event: GatewayEvent) -> bool {
        self.deliver(event)
    }

    /// v0.10.1 — publish to the SSE fan-out (web console + the inline-wait
    /// subscriber) WITHOUT the IM egress leg: the answer belongs in the record
    /// but has no human addressee in the chat right now. Returns the same
    /// pump-liveness signal as [`Self::send`] (the mpsc being closed is still
    /// "the daemon exited"), so a caller's `if !send { break }` is unchanged.
    fn send_broadcast_only(&self, event: GatewayEvent) -> bool {
        let live = !self.mpsc.is_closed();
        if !live {
            self.log_consumer_gone(&event);
        }
        let _ = self.broadcast.send(event);
        live
    }

    /// The mpsc leg shared by every send shape. A closed mpsc is the pump's
    /// stop signal, and every pump stops on it, so it is logged HERE (once
    /// per stopping pump, every send site covered): outside daemon shutdown
    /// it means no session's reply reaches IM/web/turns any more (issue #210:
    /// the consumer died during ENOSPC and every pump stopped silently).
    fn deliver(&self, event: GatewayEvent) -> bool {
        match self.mpsc.send(event) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::SendError(event)) => {
                self.log_consumer_gone(&event);
                false
            }
        }
    }

    fn log_consumer_gone(&self, event: &GatewayEvent) {
        let sid = event.sid.as_deref().unwrap_or("-");
        if self.closing.load(std::sync::atomic::Ordering::SeqCst) {
            tracing::debug!(
                sid,
                event_id = %event.id,
                "patele-im: delivery closed for shutdown; stopping this session's event pump"
            );
            return;
        }
        tracing::error!(
            sid,
            event_id = %event.id,
            channel = %event.channel,
            "patele-im: gateway event consumer is gone; stopping this session's event pump"
        );
    }
}

/// A live session's delivery route ([`Gateway::reply_target_for`]): the
/// frontend chat its output goes to, plus — on a channel that gives every
/// session its own thread — that session's thread, so a file, a question or an
/// approval prompt the session raises lands in the thread it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTarget {
    /// IM/web channel name.
    pub channel: String,
    /// Platform chat/recipient id within `channel`.
    pub chat_id: String,
    /// The session's platform thread (chat `thread_ts`); `None` on a
    /// single-stream channel.
    pub thread_ts: Option<String>,
}

impl ReplyTarget {
    fn from_key(key: &ChatKey) -> Self {
        Self {
            channel: key.channel.clone(),
            chat_id: key.chat_id.clone(),
            thread_ts: key.thread.clone(),
        }
    }
}

/// A live `patele-chat-*` process with no matching tracked gateway session —
/// a survivor of a prior daemon. The process name carries only slug+sid (not
/// the owning chat), so orphans are a global concern and are never attributed
/// to a single chat's `/sessions`.
///
/// v0.8.8 F1 — the name's trailing segment is now the gateway `sid` (`s<N>`),
/// not a role: an orphan/untracked pane cannot recover a role attribute from
/// its name, so display shows the sid (accepted UX cost of sid-keyed panes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanSession {
    /// Full process/tmux session name (`patele-chat-<slug>-<sid>`).
    pub name: String,
    /// Project slug parsed from the name.
    pub slug: String,
    /// Gateway session id (`s<N>`) parsed from the name (post-F1 the trailing
    /// segment is the sid, not a role).
    pub sid: String,
}

/// Reconciliation of live chat-mode processes against this gateway's tracked
/// sessions. See [`Gateway::reconcile_chat_sessions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInventory {
    /// Live `patele-chat-*` names that map to a tracked gateway session.
    pub tracked: Vec<String>,
    /// Live `patele-chat-*` names with no tracked session (orphans).
    pub orphans: Vec<OrphanSession>,
}

/// A serializable, read-only snapshot of one tracked gateway session
/// (V0.8.6 W5b — the resource API spine). Produced by
/// [`Gateway::session_views`] under a brief lock (fields are cloned; no
/// `.await` is held), so the web layer can list live sessions without
/// reaching into the gateway's private maps. `vendor` is stringified
/// (`"pi"`) to keep the wire shape stable independent of
/// the harness enum. `current` is true when the session is the active one
/// for *any* chat the gateway is routing (the web console is a global
/// operator view, so "current for someone" is the useful hint). `status`
/// is a cheap, synchronous liveness label — the async per-session model /
/// context detail stays in `/sessions` (which `.await`s `thread_status`).
// `Eq` dropped (v0.8.22 P1): `cost_usd: Option<f64>` is PartialEq-only (`f64`
// has no total order → no `Eq`). Every existing comparison site uses
// `assert_eq!`/`==`, which only need `PartialEq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    /// Gateway session id (`s{n}`) — the network-API session namespace.
    pub sid: String,
    /// Project slug the session runs in.
    pub project: String,
    /// Agent role (`.claude/agents/<role>.md`).
    pub role: String,
    /// Vendor, stringified (`"pi"`).
    pub vendor: String,
    /// v0.8.7 W2 (DB.1) — permission posture, stringified (`"skip"` /
    /// `"hitl"`) so the UI / API can show whether a session prompts for
    /// non-allowlist tools. `#[serde(default)]` keeps older clients tolerant.
    #[serde(default)]
    pub permission_mode: String,
    /// v0.8.11 E2 — protocol axis, stringified (`"stream-json"` /
    /// `"terminal"`). The SPA hides the terminal tab for `stream-json`
    /// (paneless) sessions. `#[serde(default)]` keeps older clients tolerant.
    #[serde(default)]
    pub protocol: String,
    /// v0.8.11 §七 ② — host axis (reserved; `"local"` today).
    #[serde(default)]
    pub host: String,
    /// Whether this session is the active one for at least one chat.
    pub current: bool,
    /// Cheap synchronous liveness hint (`"live"` for any tracked session).
    pub status: String,
    /// Whether patele is holding an execution attachment for this session
    /// right now — the RESIDENCY axis, orthogonal to what the session is
    /// DOING ([`Self::status`] once a surface has folded in the activity
    /// resolver). One of:
    ///
    /// | value | meaning |
    /// |---|---|
    /// | `resident` | patele holds a vendor process/connection for it |
    /// | `released` | no process; the next message resumes THIS sid |
    /// | `stopped` | the user ended it (`meta.stopped_at`) |
    /// | `detached` | its body outlived the daemon; the watcher owns it |
    /// | `external` | a hand-started client's ledger node — patele never held a thread and never will (see [`patele_harness::execution::session_meta::ManagedBy::External`]) |
    ///
    /// Exists because `status: "live"` was doing both jobs and could only
    /// answer one: a persisted-but-not-resident session read as "working" on
    /// every surface that trusted it. `#[serde(default = "…")]` reads back
    /// `resident` for a payload written before the field existed, where every
    /// row WAS in the live map.
    #[serde(default = "session_view_residency_default")]
    pub residency: String,
    /// Seconds since this session's latest progress event when known.
    #[serde(default)]
    pub last_activity_seconds: Option<u64>,
    /// v0.8.22 P0-3 — RFC3339 spawn time, read from `meta.json`. Empty when
    /// the meta can't be resolved (never blocks the listing). `#[serde(default)]`
    /// keeps older clients tolerant.
    #[serde(default)]
    pub created_at: String,
    /// v0.8.22 P0-3 — RFC3339 last-turn-completion time, read from
    /// `meta.json`. Drives the SPA/IM "recency" sort and relative-time
    /// display; empty when the meta can't be resolved.
    #[serde(default)]
    pub last_active: String,
    /// v0.8.22 P1 — user-facing session title (session-title system), read
    /// from `meta.json`. `None` until the first user message is auto-titled
    /// or a vendor/explicit title is set — callers fall back to `role`/`sid`
    /// display. `#[serde(default)]` keeps older clients tolerant.
    #[serde(default)]
    pub title: Option<String>,
    /// v0.8.22 P1 — turns.jsonl line count, read from `meta.json`.
    #[serde(default)]
    pub turn_count: u64,
    /// v0.8.22 P1 — accrued priced cost (USD), read from `meta.json`. `None`
    /// when no turn has priced yet (never a faked `0.0`).
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// v0.9.5 feedback fix — accrued raw token count from `meta.json`
    /// (`tokens_total`): the honest ledger number for vendors with no USD
    /// price table. `None` when no turn reported usage. `#[serde(default)]`
    /// keeps older clients tolerant.
    #[serde(default)]
    pub tokens_total: Option<u64>,
    /// Opaque model requested at spawn; omitted when the vendor default was
    /// requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// v0.9.0 W2 (F2) — delegation parent sid (the spawner's principal), or
    /// `None` for a human/root session. Drives the `/sessions` + team-view
    /// tree. `#[serde(default)]` keeps older clients tolerant.
    #[serde(default)]
    pub parent_sid: Option<String>,
    /// v0.9.0 W2 (F2/F5) — delegation depth (root = 0). `#[serde(default)]`.
    #[serde(default)]
    pub delegation_depth: u32,
    /// Whether patele holds this session's thread and can therefore send it
    /// work (dispatch / steer / stop). `true` for every managed session;
    /// `false` for a hand-started client that enrolled over `POST /mcp` — it is
    /// a real ledger node and a real delegation parent, but its own operator
    /// drives it (see [`crate::external_nodes`]). Consumers must gate every
    /// drive affordance on this rather than on "is it in the list".
    /// `#[serde(default = "…")]` reads back `true` for a payload written before
    /// the field existed, where every row was a managed session.
    #[serde(default = "session_view_driveable_default")]
    pub driveable: bool,
    /// 2026-08-19 (one sid, one body) — present when the session's OS body
    /// is alive but not driven by this daemon (it outlived the daemon that
    /// spawned it). `status` is then `"detached"`, `driveable` is `false`:
    /// messages queue behind the body; `/stop` ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached: Option<DetachedView>,
    /// How full this session's context window is (%), from its latest turn
    /// status — the headroom half of "should I keep working here or start
    /// fresh". `None` when unobserved (no turn yet, or a vendor that reports no
    /// window); never a fabricated `0`, which would read as "all the room in
    /// the world".
    ///
    /// COSTS A `turns.jsonl` TAIL READ PER ROW, so [`Gateway::session_views`]
    /// leaves it `None` and the surfaces that publish it fill it in for the
    /// rows they actually emit (see the web session list). Default-skipped:
    /// an unfilled row spends no bytes claiming ignorance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_pct: Option<u64>,
}

/// Pre-`driveable` payloads only ever described managed sessions.
fn session_view_driveable_default() -> bool {
    true
}

/// Pre-`residency` payloads only ever described live-map rows.
fn session_view_residency_default() -> String {
    RESIDENCY_RESIDENT.to_string()
}

/// patele holds a vendor process / connection for this session right now.
pub const RESIDENCY_RESIDENT: &str = "resident";
/// No process is held; the next message resumes THIS sid from `meta.json`.
pub const RESIDENCY_RELEASED: &str = "released";
/// The user explicitly ended it (`SessionMeta::stopped_at`).
pub const RESIDENCY_STOPPED: &str = "stopped";
/// Its OS body outlived the daemon that spawned it; the body watcher owns it.
pub const RESIDENCY_DETACHED: &str = "detached";
/// A hand-started client's ledger node — never patele's to hold.
pub const RESIDENCY_EXTERNAL: &str = "external";

/// The detached-body facts a session row carries (see [`SessionView::detached`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetachedView {
    /// The surviving body's OS pid.
    pub pid: u32,
    /// RFC3339 time this daemon first saw the body detached.
    pub since: String,
    /// `daemon_restart` (found alive at startup / first touch).
    pub reason: String,
}

/// 2026-08-19 (one sid, one body) — a session whose OS body is alive but NOT
/// driven by this daemon: it outlived the daemon that spawned it (a graceful
/// stop left it finishing its turn; a crash orphaned it). The gateway never
/// spawns a second body for the sid while this one lives; the body watcher
/// waits for the exit, recovers what the body said from the vendor's own
/// record where it can, then rebuilds the session by sid and drains the
/// messages that queued behind it.
#[derive(Debug, Clone)]
pub struct DetachedBody {
    /// Gateway session id.
    pub sid: String,
    /// Project slug the session runs in.
    pub slug: String,
    /// Project directory (where the session's chat dir + body record live).
    pub cwd: PathBuf,
    /// The surviving OS process.
    pub body: SessionBody,
    /// When this daemon first saw the body detached.
    pub since: chrono::DateTime<chrono::Utc>,
    /// `daemon_restart` today (found alive at startup / first touch).
    pub reason: &'static str,
    /// Set while patele is ending this body's process, and why: `stopping`
    /// (a user stop — the watcher leaves it to the stop), `interrupted` (a
    /// user `/interrupt`) or `ended_idle` / `ended_stalled` (a queued turn was waiting on a
    /// body gone idle or stalled). The watcher records the exit under it.
    pub ending: Option<&'static str>,
}

/// Where patele's end of one detached body stands (see `Gateway::body_ends`).
#[derive(Debug, Clone)]
enum BodyEnd {
    /// The kill is running; nothing about this body may be reported yet.
    /// `token` names this kill, so only it writes the outcome; `since` lets a
    /// hand-over that never comes (its task gone) age into `Failed`.
    InProgress { token: u64, since: Instant },
    /// The body is gone; what it left running, for the report.
    Ended(Vec<session_body::Orphan>),
    /// The kill failed; the mark must be lifted and the body watched again.
    Failed,
}

impl DetachedBody {
    fn error(&self) -> GatewayRequestError {
        GatewayRequestError::SessionBodyDetached {
            sid: self.sid.clone(),
            pid: self.body.pid,
            since: self.since.to_rfc3339(),
        }
    }

    fn view(&self) -> DetachedView {
        DetachedView {
            pid: self.body.pid,
            since: self.since.to_rfc3339(),
            reason: self.reason.to_string(),
        }
    }
}

/// What the body gate found for a sid about to be rebuilt.
enum BodyGate {
    /// No body record, or the record was cleared by an observed exit.
    Clear,
    /// A record was there but its process is gone: the body exited while no
    /// daemon was watching. The rebuild proceeds; the watcher runs a
    /// post-mortem recovery for whatever that body said unobserved.
    PostMortem(SessionBody),
}

/// What `Gateway::start_session` reports back so a receipt can name the
/// session it created and its posture.
///
/// v0.8.8 F1 — sessions are keyed by sid (one `(project, role)` can host many),
/// so every `start_session` is a FRESH spawn: there is no longer a reuse path
/// that could silently downgrade a requested `hitl` to a live pane's `skip`.
/// `permission_mode` is therefore always exactly the requested mode (the prior
/// R-M2 "actual vs requested" divergence + the `reused` flag are gone with the
/// dedup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOutcome {
    /// The gateway session id (`s{n}`) — always freshly minted.
    pub id: String,
    /// The session's permission posture (always the requested mode on a fresh
    /// spawn).
    pub permission_mode: PermissionMode,
}

/// The one carriage for an explicit model / reasoning-effort choice made at
/// spawn time. `None` fields keep the existing defaults (role frontmatter
/// `model:` for the model, vendor default for effort). Passed by value
/// through `create_session_api_on_host` → `start_session` →
/// `plan_new_session`, and filled by every entry point: REST
/// (`spawn_tuning_from_form`), MCP `agent`, IM `/new model= effort=`.
///
/// **No entry point may second-guess it.** Both facets ride to the vendor
/// verbatim for every vendor; patele does not filter them against any cached
/// capability table, because a dropped facet reaches the caller as a
/// successful spawn that quietly ran at the default, while an unsupported
/// token reaches them as the vendor's own error — the second is the honest
/// one. Discovery affordances (`GET /api/v1/models`, the MCP `status` panel)
/// exist so a caller can pick well; they are never a gate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnTuning {
    /// Explicit model id; overrides the role's `model:` frontmatter.
    pub model: Option<String>,
    /// Explicit reasoning-effort token (vendor-specific value set — the
    /// vendor validates it; see `SpawnCtx::effort`).
    pub effort: Option<String>,
    /// Explicit vendor session-mode token (a legacy agent preset, an Pi
    /// session mode — the vendor validates it; see `SpawnCtx::mode`).
    pub mode: Option<String>,
}

impl SpawnTuning {
    /// Normalize: trim + drop empty strings so `Some("")` never leaks.
    fn normalized(self) -> Self {
        let clean = |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self {
            model: clean(self.model),
            effort: clean(self.effort),
            mode: clean(self.mode),
        }
    }
}

/// Result returned by the web/resource session creation path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSessionOutcome {
    /// The freshly minted gateway session id (`s{n}`).
    pub sid: String,
}

/// Stable machine classifications for gateway 5xx responses. Human messages
/// remain the primary error text; HTTP/MCP layers may add `error_code` from
/// this enum without changing existing strings.
#[derive(Debug, thiserror::Error)]
pub enum GatewayRequestError {
    /// The request could not reach its vendor phase within the queue budget.
    #[error("gateway queue deadline elapsed before vendor work could start")]
    QueueDeadline,
    /// A cold or dead-thread resume failed before the session became live.
    #[error("session resume failed: {0}")]
    SessionResumeFailed(String),
    /// The vendor did not acknowledge a submitted turn within its own budget.
    #[error("vendor submit timed out for session {sid}")]
    VendorSubmitTimeout {
        /// Gateway session id.
        sid: String,
    },
    /// The vendor transport closed before accepting the turn.
    #[error("vendor channel closed for session {sid}: {detail}")]
    VendorChannelClosed {
        /// Gateway session id.
        sid: String,
        /// Adapter-provided close reason.
        detail: String,
    },
    /// Capacity cleanup could not complete its durable bookkeeping.
    #[error("capacity eviction failed: {0}")]
    CapacityEvictionFailed(String),
    /// A storage-backed lookup found unreadable or corrupt data.
    #[error("storage read is corrupt: {0}")]
    StorageReadCorrupt(String),
    /// A durable record this operation depends on could not be written. The
    /// operation itself may well have happened — this says only that a restart
    /// will not know about it.
    #[error("storage write failed: {0}")]
    StorageWriteFailed(String),
    /// A session/watch was replaced while unlocked work was in flight.
    #[error("session generation changed while work was in flight: {0}")]
    SessionGenerationConflict(String),
    /// 2026-08-19 (one sid, one body) — the session's OS body is still alive
    /// from before a daemon restart and this daemon is not driving it; no
    /// second body is spawned while it lives. Turns queue behind it; `/stop`
    /// ends it now.
    #[error(
        "session {sid} is still finishing a turn that started before patele restarted \
         (body pid {pid}, unobserved since {since}); no second body is started while it \
         runs — messages queue behind it, `/stop` ends it now"
    )]
    SessionBodyDetached {
        /// Gateway session id.
        sid: String,
        /// The surviving body's OS pid.
        pid: u32,
        /// RFC3339 time this daemon first saw the body detached.
        since: String,
    },
}

impl GatewayRequestError {
    /// Stable additive wire code for HTTP and MCP callers.
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::QueueDeadline => "gateway_queue_deadline",
            Self::SessionResumeFailed(_) => "session_resume_failed",
            Self::VendorSubmitTimeout { .. } => "vendor_submit_timeout",
            Self::VendorChannelClosed { .. } => "vendor_channel_closed",
            Self::CapacityEvictionFailed(_) => "capacity_eviction_failed",
            Self::StorageReadCorrupt(_) => "storage_read_corrupt",
            Self::StorageWriteFailed(_) => "storage_write_failed",
            Self::SessionGenerationConflict(_) => "session_generation_conflict",
            Self::SessionBodyDetached { .. } => "session_body_detached",
        }
    }
}

/// What a thinking-level switch did, as the API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortSwitch {
    /// The level the session is now recorded at (pi's own token, verbatim).
    pub effort: String,
    /// Whether a RESIDENT process was actually switched. `false` = the pick was
    /// recorded for the next resume (the session held no process).
    pub applied: bool,
}

/// What a model switch did, as the API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSwitch {
    /// The model the session is now recorded at (canonical `provider/model`).
    pub model: String,
    /// Whether a RESIDENT process was actually switched. `false` = the pick was
    /// recorded for the next resume (the session held no process).
    pub applied: bool,
}

/// Overall queue budget for one externally-entered gateway operation. Vendor
/// RPCs retain their independent timeout; this deadline only bounds time spent
/// waiting to reach the vendor phase.
#[derive(Debug, Clone, Copy)]
pub struct GatewayDeadline {
    expires_at: Instant,
}

impl GatewayDeadline {
    /// Start a queue deadline at the external request entry point.
    pub fn start() -> Self {
        Self {
            expires_at: Instant::now() + gateway_queue_deadline_duration(),
        }
    }

    /// Acquire the shared registry within this operation's queue budget.
    /// Entry-point crates use this for their own short resolve/auth phases so
    /// waiting before the shared helper cannot silently escape the deadline.
    pub async fn lock<'a>(
        self,
        gateway: &'a Arc<tokio::sync::Mutex<Gateway>>,
    ) -> Result<crate::latency::GatewayLockGuard<'a>> {
        let requested_at = Instant::now();
        let guard = tokio::time::timeout_at(self.expires_at.into(), gateway.lock())
            .await
            .map_err(|_| GatewayRequestError::QueueDeadline)?;
        Ok(crate::latency::instrument_gateway_guard(
            guard,
            requested_at.elapsed(),
            "gateway.deadline",
        ))
    }

    fn ensure_vendor_phase_can_start(self) -> Result<()> {
        if Instant::now() >= self.expires_at {
            Err(GatewayRequestError::QueueDeadline.into())
        } else {
            Ok(())
        }
    }
}

impl Gateway {
    /// Serialize retries for one MCP spawn idempotency key without occupying
    /// the global registry mutex during vendor startup.
    pub async fn claim_spawn_idempotency(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        project: &str,
        key: &str,
        deadline: GatewayDeadline,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let claims = Arc::clone(&deadline.lock(gateway).await?.spawn_claims);
        let claim_key = ChatKey::new("mcp-idempotency", project, key);
        tokio::time::timeout_at(deadline.expires_at.into(), claims.lock_for(&claim_key))
            .await
            .map_err(|_| GatewayRequestError::QueueDeadline.into())
    }
}

impl CreateSessionOutcome {
    /// Borrow the session id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.sid
    }
}

impl std::ops::Deref for CreateSessionOutcome {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.sid
    }
}

impl AsRef<str> for CreateSessionOutcome {
    fn as_ref(&self) -> &str {
        &self.sid
    }
}

impl std::fmt::Display for CreateSessionOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.sid)
    }
}

impl PartialEq<&str> for CreateSessionOutcome {
    fn eq(&self, other: &&str) -> bool {
        self.sid == *other
    }
}

impl PartialEq<CreateSessionOutcome> for &str {
    fn eq(&self, other: &CreateSessionOutcome) -> bool {
        *self == other.sid
    }
}

/// v0.8.7 W1 — what [`Gateway::session_resolve`] hands a collector so it can
/// tail a child session's transcript without reaching into the gateway's
/// private session map. Pure data (no adapter handle).
///
/// v0.8.8 F1 — the transcript path is now `.patele/chat/<sid>/turns.jsonl`
/// (keyed by `sid`, not role), so collectors read via `sid`; `role` stays as
/// a content/display label, and `vendor` is added for the collect acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionResolve {
    /// Gateway session id (`s{n}`) — the transcript directory key.
    pub sid: String,
    /// Agent role — display/content label only (no longer the transcript key).
    pub role: String,
    /// Vendor, stringified (`"pi"`).
    pub vendor: String,
    /// Project slug the session runs in.
    pub project: String,
    /// Absolute working dir hosting `.patele/chat/<sid>/turns.jsonl`.
    pub project_dir: PathBuf,
}

/// What [`Gateway::rename_session`] hands its callers — everything both
/// frontends need to render an honest receipt without re-deriving anything:
/// the title actually stored (rule-truncated), what it replaced, and what the
/// VENDOR did with it. Kept as one value so the IM receipt and the web PATCH
/// response describe the same rename in the same terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRename {
    /// The renamed session's sid.
    pub sid: String,
    /// The cleaned title actually persisted to `meta.json`.
    pub title: String,
    /// The title this replaced; `None` when the session had none yet.
    pub previous: Option<String>,
    /// Vendor, stringified — the subject of `vendor_sync`'s message.
    pub vendor: String,
    /// Whether the vendor's own title surface took the new title.
    pub vendor_sync: TitleSync,
}

/// v0.9.0 W1 (F1) — the authenticated identity of a `session_*` MCP caller,
/// resolved by [`Gateway::verify_session_principal`] from the `(sid, secret)`
/// PRINCIPAL the caller presents. Generalizes the retired cto-only
/// `(role, secret)` gate: authorization is now "any live session that holds
/// this secret", with `role` demoted to an audit/display label. The gate reads
/// `slug` from the resolved session (never the caller-supplied `_caller_slug`)
/// so a caller can only operate its OWN project.
///
/// HONEST SCOPE unchanged: under the single-OS-uid full-trust model this only
/// RAISES THE BAR (a same-uid process can read another's env / files and
/// recover the secret); it is NOT a hard boundary. Real isolation = per-agent
/// OS user / sandbox (deferred). See `patele_core::session_secret`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerCtx {
    /// The caller session's own gateway sid (`s{n}`).
    pub sid: String,
    /// The caller session's project slug — the authoritative project scope.
    pub slug: String,
    /// The caller session's role — audit/display label only (not authorization).
    pub role: String,
    /// v0.9.0 W2 (F2/F5) — the caller session's delegation depth (root = 0),
    /// read from the live map. The child's depth = this + 1; the
    /// `delegation.max_depth` guardrail caps it.
    pub depth: u32,
}

/// The public projection of a verified principal (the registry's own record
/// carries face facts the authorization path has no business reading).
fn caller_ctx(matched: crate::principals::PrincipalMatch) -> CallerCtx {
    CallerCtx {
        sid: matched.sid,
        slug: matched.slug,
        role: matched.role,
        depth: matched.depth,
    }
}

/// One lock hold's worth of facts for the MCP tool-face resolver
/// ([`Gateway::session_face_context`]).
///
/// Every field is an IN-MEMORY read. The face used to be reconstructed from
/// the session's `meta.json`, which lands on disk AFTER the child process's
/// first `initialize` / `tools/list` — so a `tools:"none"` child was served
/// the full face on the one fetch its MCP client ever makes (measured
/// 2026-08-31, daemon.log: `tools=Some(6)` at 19:51:21.285, session live at
/// 19:51:21.329, and a real `status` call at 19:56:08). The face-deciding
/// facts now ride the principal record, which is minted before the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFaceContext {
    /// `agent{tools}` as hired: `None` = full, `"read"` / `"none"` narrow it.
    pub tool_face: Option<String>,
    /// No delegation parent: its own human is at the other end.
    pub is_root: bool,
    /// `delegation.max_depth` in force right now.
    pub max_depth: u32,
    /// A chat is wired to this session, so `chat_send_file` can reach one.
    pub has_reply_target: bool,
    /// patele can push a completion notification INTO this session (it holds
    /// or can resume its thread). False for an enrolled hand-started client:
    /// MCP is client-dial-in, so there is no conversation to append to.
    pub pushable: bool,
}

/// v0.9.0 W2 (F2/F5) — the resolved delegation parent for an `agent` spawn.
/// `Some` for an Ambient (agent-initiated) spawn — the child links to it and
/// the F5 guardrails apply; `None` for an Admin/human spawn (root, unrestricted).
#[derive(Debug, Clone)]
pub struct DelegationParent {
    /// The spawning principal's sid (the child's `parent_sid`).
    pub sid: String,
    /// The spawning principal's delegation depth (child depth = this + 1).
    pub depth: u32,
    /// The spawning principal's role at delegation time (audit label).
    pub role: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedGatewayRoute {
    chat: ChatKey,
    value: String,
}

/// v0.8.21 Wave-2 — the gateway's persisted ROUTING snapshot
/// (`~/.patele/state/gateway/routing.json`). Holds only the transient per-chat
/// focus (`default_project` / `current_project` / `current_session`) plus
/// `live_sids` (the set of sessions resident in the live map at last persist).
/// Session CONTENT is NOT here — it lives in each session's `meta.json` (the
/// SoT); on restart `live_sids` is cold-start rebuilt from those meta files.
/// This struct replaces the retired `SavedGatewayState.sessions` vec.
#[derive(Debug, Serialize, Deserialize)]
struct RoutingState {
    default_project: String,
    current_project: Vec<SavedGatewayRoute>,
    current_session: Vec<SavedGatewayRoute>,
    /// sids live at last persist; rebuilt from meta.json on next start.
    live_sids: Vec<String>,
}

/// v0.8.21 Wave-2 — the sync-computed inputs needed to spawn + insert a
/// rebuilt session. Splitting "plan" (sync, cheap) from "spawn" (the slow
/// `start_thread` await) lets the batch-restore path run the await OUTSIDE the
/// gateway lock — so a concurrent web `POST /sessions` never waits behind a
/// stale session's `system:init` — while the on-demand resume path runs the
/// same core under its already-held lock. One construction site, no drift.
struct MetaRebuildPlan {
    generation: u64,
    sid: String,
    slug: String,
    role: String,
    vendor: AgentVendor,
    protocol: SessionProtocol,
    host: String,
    wire_slug: String,
    permission_mode: PermissionMode,
    parent_sid: Option<String>,
    delegation_depth: u32,
    /// `meta.tool_face`, replayed so the resumed process is served the SAME
    /// face its first process was (the principal is the face's home; meta is
    /// the restart-surviving copy).
    tool_face: Option<String>,
    /// Canonical owner (from meta, else the rebuild's reply target).
    owner: ChatKey,
    /// @mention handle = role, else sid for a roleless session.
    handle: String,
    model_id: Option<String>,
    /// Replayed from `meta.effort`, exactly like `model_id` above.
    effort: Option<String>,
    /// Replayed from `meta.mode`, exactly like `effort` above.
    mode: Option<String>,
    secret: String,
    cwd: PathBuf,
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    /// 2026-08-19 — the body record found GONE by the gate (exited unobserved);
    /// `apply_rebuilt_session` hands it to the watcher for post-mortem recovery.
    post_mortem: Option<SessionBody>,
    /// v0.9.0 W3 (G10) — snapshot of `Gateway::project_paths`/`remote_host_proxy`
    /// (cheap clones, taken sync under the lock) so [`Gateway::spawn_for_plan`]
    /// — self-less, runs OUTSIDE the lock in the batch-restore path — can
    /// re-gate a non-local `host` right before the slow spawn: online +
    /// registered → `SpawnCtx::remote` is populated; offline/unregistered →
    /// readable `Err`, and the caller must NOT fall back to a local respawn.
    patele_root: Option<PathBuf>,
    remote_proxy: Option<Arc<dyn crate::remote_host::RemoteHostProxy>>,
}

/// v0.8.x (concurrency review §4.1 P1) — the sync-computed inputs needed to
/// spawn + insert a BRAND NEW session (fresh `/new`, the implicit
/// first-message spawn `ensure_current_session` drives, and a bot template).
/// Same split as [`MetaRebuildPlan`]: "plan" (sync, cheap — resolves the
/// project/role/model, mints the sid + secret) is separated from "spawn" (the
/// slow `start_thread` await) so a caller that holds the gateway across a
/// wider critical section (today: every existing caller) can still do so
/// unchanged, while the hot-path entry point
/// ([`Gateway::handle_message_shared`]) drops the lock between the two. One
/// construction site (`plan_new_session`), no drift between the inline and
/// lock-dropping callers.
struct NewSessionPlan {
    generation: u64,
    id: String,
    /// Canonical resource owner used by session ACL and persisted meta.
    owner: ChatKey,
    /// Concrete frontend route used for async answer delivery.
    reply_to: ChatKey,
    project: String,
    vendor: AgentVendor,
    role: String,
    handle: String,
    permission_mode: PermissionMode,
    protocol: SessionProtocol,
    /// v0.8.24 Track D — host axis (`local` or registered satellite id).
    host: String,
    /// Satellite-local slug used only for the remote gate / ExecSpec cwd.
    wire_slug: String,
    secret: String,
    cwd: PathBuf,
    model_id: Option<String>,
    /// Explicit reasoning effort. Persisted in `meta.effort` alongside
    /// `meta.model`, so a resume / role switch / rebuild replays the pick
    /// instead of quietly reverting one axis to the vendor default.
    effort: Option<String>,
    /// Explicit vendor session-mode pick. Persisted in `meta.mode` with the
    /// same replay contract as `effort`.
    mode: Option<String>,
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    /// v0.9.0 W2 (F2) — delegation parent sid (the spawning principal). `None`
    /// for a human/root spawn. Threaded into `meta.parent_sid` + the live
    /// `GatewaySession.parent_sid`.
    parent_sid: Option<String>,
    /// v0.9.0 W2 (F2) — the spawning principal's role at delegation time (audit
    /// label; `None` for a root spawn).
    spawned_by_role: Option<String>,
    /// v0.9.0 W2 (F2/F5) — delegation depth (root = 0; child = parent + 1).
    delegation_depth: u32,
    /// v0.9.0 W2 (F2) — explicit session title from `agent` (ledger /
    /// display). `None` → auto-titled from the first message. Never a prompt.
    title: Option<String>,
    /// The MCP tool face this session is served (`agent{tools}`): `None` =
    /// full, `"read"` / `"none"` narrow it. Persisted into `meta.tool_face`
    /// so every later resume answers the same face.
    tool_face: Option<String>,
    /// v0.9.0 W3 (F3) — the exec-bridge target when `host != local`, already
    /// resolved (+ gated) by the caller's `prepare_host_for_spawn` await
    /// BEFORE `plan_new_session` mints the sid (a fresh spawn must never
    /// burn an sid on a host that turns out offline). `None` for every
    /// caller that hardcodes `host = "local"` (the implicit first-message
    /// spawn and bot templates). Threaded verbatim into `SpawnCtx::remote`.
    remote: Option<patele_harness::RemoteExecTarget>,
    patele_root: Option<PathBuf>,
    remote_proxy: Option<Arc<dyn crate::remote_host::RemoteHostProxy>>,
}

/// v0.9 T2 — sync-computed inputs needed to resume a dead child in place.
/// Same three-phase split as [`NewSessionPlan`]: plan (under lock) → spawn
/// (no lock) → apply (re-lock + generation check). `generation` is a race
/// marker from the OLD thread (`identity@started_at`); apply discards the
/// freshly spawned thread if the session vanished or was replaced meanwhile.
struct ResumeDeadPlan {
    session_id: String,
    project: String,
    role: String,
    owner: ChatKey,
    vendor: AgentVendor,
    protocol: SessionProtocol,
    /// v0.9.0 W3 (G10) — the session's host (from the live `GatewaySession`,
    /// which mirrors `meta.host`); `"local"` for the overwhelming majority.
    host: String,
    wire_slug: String,
    permission_mode: PermissionMode,
    secret: String,
    cwd: PathBuf,
    model_id: Option<String>,
    /// Replayed from `meta.effort`, exactly like `model_id` above.
    effort: Option<String>,
    /// Replayed from `meta.mode`, exactly like `effort` above.
    mode: Option<String>,
    adapter: Arc<dyn HarnessAdapter + Send + Sync>,
    /// Live-entry epoch captured during planning. Apply aborts if the entry was
    /// replaced or removed while the vendor spawn was in flight.
    fenced_generation: u64,
    /// The generation of the thread this resume is about to START — minted
    /// ONCE here, stamped into its `SpawnCtx` (so its observations carry it)
    /// and installed on the live entry by apply.
    ///
    /// `docs-local/issues/#14②` — these were two different values before: the
    /// plan passed the OLD entry's epoch to the adapter while apply minted a
    /// second one for the live map, so a resumed thread's `status.json` stamp
    /// disagreed with `GatewaySession.generation` and a pin could be judged
    /// against a generation no thread ever wrote.
    generation: u64,
    /// v0.9.0 W3 (G10) — see `MetaRebuildPlan::patele_root` / `remote_proxy`;
    /// same re-gate contract, performed by `spawn_for_resume_plan`.
    patele_root: Option<PathBuf>,
    remote_proxy: Option<Arc<dyn crate::remote_host::RemoteHostProxy>>,
}

/// What [`Gateway::plan_ensure_current_session`] decided: either the chat
/// already has a session (nothing to do), or a brand-new one must be spawned
/// (the caller runs [`Gateway::spawn_for_new_session_plan`] + applies it).
enum EnsureSessionOutcome {
    AlreadyHasSession,
    // Boxed — `NewSessionPlan` is ~264 bytes and `AlreadyHasSession` carries
    // none, so boxing keeps the enum itself small regardless of which arm.
    Spawn(Box<NewSessionPlan>),
}

/// v0.8.x (concurrency review §4.1 P1) — per-chat spawn single-flight for the
/// inbound hot path. DELIBERATELY a lock separate from the gateway's own
/// `Arc<tokio::sync::Mutex<Gateway>>` — the same independent-lock house
/// pattern [`crate::pending::PendingInteractions`] already uses (see
/// `Gateway::pending`). [`Gateway::handle_message_shared`] uses this to
/// serialize the rare case where two concurrent inbound messages for the SAME
/// chat both observe "no session yet": only the first actually spawns, the
/// second just waits for the first's per-chat guard to release, then
/// re-checks (finds the session the first one just created) instead of
/// spawning a duplicate. Built on `tokio::sync::Mutex`'s own correct, FIFO
/// wait queue rather than a hand-rolled `Notify` (which has a well-known
/// registration-timing footgun if the "check, then wait" isn't done
/// carefully) — a second caller for the same chat simply blocks on
/// `.lock_owned().await` until the first's guard drops. Entries are never
/// removed: one tiny `tokio::sync::Mutex<()>` per DISTINCT chat that has ever
/// hit the implicit-spawn path, bounded exactly like the gateway's own
/// `current_project`/`current_session` maps (a chat is permanent once first
/// seen).
///
/// v0.9 T2 — also per-sid single-flight for dead-child resume
/// ([`Gateway::resume_dead_session_shared`] / [`Gateway::resume_dead_session`]):
/// concurrent resumes of the SAME sid serialize so the second waiter re-plans
/// after the first finishes (and may find the session already live or gone).
#[derive(Default)]
struct SpawnClaims {
    per_chat: std::sync::Mutex<BTreeMap<ChatKey, Arc<tokio::sync::Mutex<()>>>>,
    per_sid: std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SpawnClaims {
    fn new() -> Self {
        Self::default()
    }

    /// Acquire (waiting if necessary) the single-flight claim for `chat`.
    ///
    /// Keyed exactly like the `current_session` slot the claim guards
    /// ([`ChatKey::thread_focus_key`]): one claim per chat — per THREAD on a
    /// channel that threads sessions, so two new threads spawn concurrently
    /// while two messages racing into one new thread still spawn once.
    async fn lock_for(&self, chat: &ChatKey) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = {
            let mut map = self.per_chat.lock().unwrap();
            Arc::clone(
                map.entry(chat.thread_focus_key())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        entry.lock_owned().await
    }

    /// Acquire (waiting if necessary) the single-flight claim for `sid`.
    /// Same FIFO house pattern as [`Self::lock_for`], keyed by session id so
    /// two concurrent dead-child resumes of the same sid never double-spawn.
    ///
    /// LOCK ORDER INVARIANT (v0.9 T2 review fix): acquire this claim strictly
    /// BEFORE the gateway lock; never await it while holding the gateway lock
    /// (ABBA deadlock — the claim holder needs the gateway lock for its
    /// plan/apply phases). Consequently only the shared lock-free resume
    /// flavor takes it; the `&mut self` flavor (already under the caller's
    /// gateway lock) relies on the apply-phase generation check instead.
    async fn lock_for_sid(&self, sid: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = {
            let mut map = self.per_sid.lock().unwrap();
            Arc::clone(
                map.entry(sid.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        entry.lock_owned().await
    }
}

/// A gateway-owned command (v0.8.5 P1): the single source of truth for the
/// command names the gateway handles itself + their menu/help metadata.
/// `is_gateway_command`, `/help`, and the channel menu registration all
/// derive from this table — no hand-copied lists drifting apart.
pub struct GatewayCommandSpec {
    /// Command name including the leading `/` (e.g. `"/new"`).
    pub name: &'static str,
    /// Short argument hint for `/help` (e.g. `"<id>"`); `None` for zero-arg.
    pub arg_hint: Option<&'static str>,
    /// One-line description for `/help` and the channel menu.
    pub help: &'static str,
    /// Show in the channel command menu. Zero-arg commands read well in a
    /// menu; arg-bearing ones still work but the menu only types the name.
    pub in_menu: bool,
}

/// The gateway's own commands. Everything else `/…` is forwarded to the
/// current session's agent via `handle_directive`.
pub const GATEWAY_COMMANDS: &[GatewayCommandSpec] = &[
    // v0.9.x (owner req) — high-frequency fleet views lead the Telegram command
    // menu (/status · /sessions · /projects), then session lifecycle, then the
    // rarer verbs. Dispatch is a `match` on the name (below), so this order only
    // drives the menu + /help; reordering is presentation-only.
    GatewayCommandSpec {
        name: "/status",
        arg_hint: None,
        help: "fleet health — per-session idle/working/stuck + model·ctx",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/list",
        arg_hint: Some("[all]"),
        help: "list this project's sessions (`all` = every project)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/sessions",
        arg_hint: Some("[all]"),
        help: "list this project's sessions (`all` = every project)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/mcp",
        arg_hint: None,
        help: "check this session's patele tool face (and what restores it)",
        in_menu: false,
    },
    GatewayCommandSpec {
        name: "/inbox",
        arg_hint: Some("[<time> <text>|cancel <dN>]"),
        help: "list, schedule, or cancel delayed user messages",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/project",
        arg_hint: None,
        help: "list projects",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/projects",
        arg_hint: None,
        help: "list projects",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/new",
        arg_hint: Some("[pi] [role] [model=<id>] [effort=<level>] [mode=<mode>]"),
        help: "start a new session (model=/effort= go to the vendor as typed)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/use",
        // No `|` inside `<…>`: chat reads `<a|b>` as its own link syntax.
        arg_hint: Some("<id> | @<role>"),
        // v0.8.23 review §3.2-5 — `@role` is a shorthand for "the most
        // recently active session with that role" (silent recency tie-break;
        // an unmatched role lists what IS available).
        help: "switch to a session (`@role` = most-recent session with that role)",
        // v0.8.23 review §3.2-4 — the navigation verbs were menu-invisible
        // (only zero-arg commands were advertised), hiding most of the
        // multi-session workflow behind `/help`. Arg-bearing commands still
        // work fine from a menu tap: Telegram inserts the bare `/name ` and
        // the description (below, via `command_menu_description`) teaches
        // the argument.
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/cd",
        arg_hint: Some("<project>"),
        help: "switch project",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/role",
        arg_hint: Some("<role>"),
        help: "switch the current session to a fresh agent role",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/stop",
        arg_hint: Some("<id>"),
        help: "stop (destroy) a session by id",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/delete",
        arg_hint: Some("<id>"),
        help: "delete a session by id (records + vendor context, irreversible)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/history",
        arg_hint: Some("[<id>]"),
        help: "show a session's recent transcript (bare = current session)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/interrupt",
        arg_hint: Some("[id]"),
        help: "interrupt the running turn (keeps the session; bare = current)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/rename",
        arg_hint: Some("[<id>] <title>"),
        help: "rename a session (bare = current; syncs the vendor's own title)",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/newproject",
        arg_hint: Some("<slug> <path>"),
        help: "scaffold + register a project, then switch into it",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/help",
        arg_hint: None,
        help: "show gateway commands",
        in_menu: true,
    },
];

/// Vendor passthrough commands patele advertises in the channel menu even
/// though they are NOT gateway commands: they are forwarded to the session's
/// agent as directives by [`Directive`] handling (`/model` → `set_model`,
/// `/thinking` → `set_thinking_level`), and a bare `/model` / `/thinking`
/// opens the same picker the session-control buttons offer. They must stay
/// OUT of [`GATEWAY_COMMANDS`] — [`Gateway::is_gateway_command`] iterates that
/// list and would otherwise swallow the command before it reaches the
/// directive path — so they are merged into the menu / help separately below.
const PASSTHROUGH_MENU_COMMANDS: &[GatewayCommandSpec] = &[
    GatewayCommandSpec {
        name: "/model",
        arg_hint: None,
        help: "list models, then switch the current session",
        in_menu: true,
    },
    GatewayCommandSpec {
        name: "/thinking",
        arg_hint: None,
        help: "list thinking levels, then switch the current session",
        in_menu: true,
    },
];

/// The [`GATEWAY_COMMANDS`] entries flagged `in_menu` (plus the advertised
/// [`PASSTHROUGH_MENU_COMMANDS`]), mapped to the channel-facing
/// [`crate::transport::CommandSpec`] shape (v0.8.5 P1). The daemon calls this
/// once at startup and hands the result to each channel's
/// [`crate::transport::Channel::register_commands`]. Other passthrough vendor
/// slashes (`/compact`, …) deliberately stay out of the menu — they are
/// vendor-relative and would mislead. `name` keeps the leading `/` (each channel strips it
/// if its API wants bare names, e.g. Telegram `setMyCommands`).
///
/// v0.8.23 review §3.2-4 — navigation verbs that take an argument (`/use`,
/// `/cd`, `/role`, `/stop`, `/interrupt`, `/newproject`) are now `in_menu`
/// too (a menu tap still only inserts the bare command name — the channel
/// has no per-command "fill in the blank" affordance), so their
/// `command_menu_description` weaves the `arg_hint` into the description
/// the menu shows, teaching the user what to type next.
pub fn menu_command_specs() -> Vec<crate::transport::CommandSpec> {
    GATEWAY_COMMANDS
        .iter()
        .chain(PASSTHROUGH_MENU_COMMANDS)
        .filter(|c| c.in_menu)
        .map(|c| crate::transport::CommandSpec {
            name: c.name.to_string(),
            description: command_menu_description(c),
        })
        .collect()
}

/// Menu-facing description for one [`GatewayCommandSpec`]: the arg hint
/// woven in front of the help text (e.g. `"<id|@role> — switch to a
/// session…"`) so an arg-bearing command's menu entry still teaches the
/// argument even though tapping it only inserts the bare command name.
/// Zero-arg commands are unaffected (just their `help`).
fn command_menu_description(c: &GatewayCommandSpec) -> String {
    match c.arg_hint {
        Some(hint) => format!("{hint} — {}", c.help),
        None => c.help.to_string(),
    }
}

/// v0.9.x (owner req) — the recommended next command appended as the last line
/// of a slash-command reply on IM, so each action teaches the natural next step
/// (e.g. `/use s62` → `using session s62` → `↓ 查看状态 → /status`). Format:
/// `↓ <描述> → /<cmd>`. Returns `None` for self-contained commands: `/status`
/// bakes its own `/projects` tail and the list commands (`/sessions`,
/// `/projects`) carry their own navigation, so appending here would double up;
/// vendor passthroughs (`/model`, `/compact`, …) are not gateway commands and
/// never reach this. Web is unaffected — its control face (`submit_web_sid`)
/// does not call this, and web navigates by GUI.
const NEXT_HINT_STATUS: &str = "↓ 查看状态 → /status";
const NEXT_HINT_SESSIONS: &str = "↓ 本项目会话 → /sessions";

/// What to offer after a command's reply. On a channel that renders buttons
/// it becomes a row of buttons under the reply (see
/// [`Gateway::reply_with_next_step`]); elsewhere the text footer
/// ([`NextStep::hint`]), when there is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextStep {
    /// The chat's session was just created / switched / steered: its controls.
    Session,
    /// The chat's session set changed: the session list.
    Sessions,
    /// `/status` already shows the session: just its controls, no footer.
    SessionControls,
    /// `/help`: the main menu, so nothing has to be typed.
    Menu,
    /// The next session was just preset: change its model or project.
    Preset,
}

impl NextStep {
    fn hint(self) -> Option<&'static str> {
        match self {
            Self::Session => Some(NEXT_HINT_STATUS),
            Self::Sessions => Some(NEXT_HINT_SESSIONS),
            Self::SessionControls | Self::Menu | Self::Preset => None,
        }
    }
}

fn command_next_step(cmd: &str) -> Option<NextStep> {
    Some(match cmd {
        "/new" | "/use" | "/role" | "/interrupt" | "/account" => NextStep::Session,
        "/stop" | "/delete" | "/rename" | "/cd" | "/newproject" => NextStep::Sessions,
        "/status" => NextStep::SessionControls,
        "/help" => NextStep::Menu,
        _ => return None,
    })
}

/// A button click that stands for a typed command (`act:<what>`): the
/// whitelist of commands a button may run, as the text a user would type.
/// Anything else is refused — a button can do nothing typing could not.
fn button_action_command(action: &str) -> Option<String> {
    let command = match action {
        "status" => "/status",
        "sessions" => "/sessions",
        "projects" => "/projects",
        "help" => "/help",
        "model" => "/model",
        "effort" => "/effort",
        "interrupt" => "/interrupt",
        _ => {
            // `new-effort:<effort>:<vendor>[:<model>]` — the effort leads
            // because it never contains a `:` while a model id may.
            let (effort, spec) = match action.strip_prefix("new-effort:") {
                Some(rest) => {
                    let (effort, spec) = rest.split_once(':')?;
                    (Some(effort), spec)
                }
                None => (None, action.strip_prefix("new:")?),
            };
            let (vendor, model) = split_vendor_model(spec);
            parse_vendor(vendor).ok()?;
            let word = |w: &str| !w.is_empty() && !w.contains(char::is_whitespace);
            let mut command = format!("/new {vendor}");
            if let Some(model) = model {
                if !word(model) {
                    return None;
                }
                command.push_str(&format!(" model={model}"));
            }
            if let Some(effort) = effort {
                if !word(effort) {
                    return None;
                }
                command.push_str(&format!(" effort={effort}"));
            }
            return Some(command);
        }
    };
    Some(command.to_string())
}

/// `<vendor>[:<model>]` — the model id is everything after the first `:` (an id
/// may itself contain one, a vendor never does).
fn split_vendor_model(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once(':') {
        Some((vendor, model)) => (vendor, Some(model)),
        None => (spec, None),
    }
}

/// One `act:` button.
fn action_option(data: &str, label: &str, weight: OptionWeight) -> MessageOption {
    MessageOption {
        data: format!("act:{data}"),
        label: label.to_string(),
        id: data.to_string(),
        weight,
    }
}

fn append_next_hint(reply: &mut String, hint: &str) {
    if !reply.is_empty() {
        reply.push('\n');
    }
    reply.push_str(hint);
}

/// Pi session files / ids already represented by patele metadata or sidecars.
fn known_pi_sessions(cwd: &Path, metas: &[SessionMeta]) -> (HashSet<PathBuf>, HashSet<String>) {
    let mut files = HashSet::new();
    let mut ids = HashSet::new();
    for meta in metas {
        if !meta.vendor_uuid.is_empty() {
            ids.insert(meta.vendor_uuid.clone());
        }
        ids.insert(format!("patele-{}", meta.sid));
    }
    let chat_base = cwd.join(".patele").join("chat");
    if let Ok(entries) = std::fs::read_dir(&chat_base) {
        for entry in entries.flatten() {
            let sidecar_path = entry.path().join("pi-state.json");
            let Ok(raw) = std::fs::read_to_string(&sidecar_path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            if let Some(id) = value.get("session_id").and_then(|v| v.as_str()) {
                ids.insert(id.to_string());
            }
            if let Some(file) = value.get("session_file").and_then(|v| v.as_str()) {
                let path = PathBuf::from(file);
                files.insert(path.canonicalize().unwrap_or(path));
            }
        }
    }
    (files, ids)
}

fn deleted_pi_sessions_path(cwd: &Path) -> PathBuf {
    cwd.join(".patele").join("deleted-pi-sessions.json")
}

fn deleted_pi_sessions(cwd: &Path) -> HashSet<String> {
    std::fs::read_to_string(deleted_pi_sessions_path(cwd))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|items| items.into_iter().collect())
        .unwrap_or_default()
}

fn record_deleted_pi_session(cwd: &Path, id: &str) {
    let mut deleted = deleted_pi_sessions(cwd);
    if !deleted.insert(id.to_string()) {
        return;
    }
    let mut items: Vec<String> = deleted.drain().collect();
    items.sort();
    if let Ok(body) = serde_json::to_string_pretty(&items) {
        let path = deleted_pi_sessions_path(cwd);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = atomic_write_durable(&path, body.as_bytes());
    }
}

impl Gateway {
    /// Mint the next THREAD generation and make it durable before it is used.
    ///
    /// Two jobs, one counter: it fences apply-phase races within this daemon
    /// (a rebuild must not install over a newer replacement), and it stamps
    /// which thread of a sid produced an observation
    /// (`docs-local/issues/#14②`, [`patele_harness::ThreadStatus::generation`]).
    /// The second job is why it is PERSISTED, exactly like the sid counter: a
    /// restart that rolled it back would let a fresh thread stamp below a pin
    /// written before the restart, and `model_pinned_generation` would then
    /// never be satisfied again. A failed persist only leaves a harmless gap.
    fn next_live_generation(&mut self) -> u64 {
        self.next_session_generation = self.next_session_generation.wrapping_add(1).max(1);
        if let Err(error) = self.persist_next_generation() {
            tracing::warn!(%error, "patele-im: persisting the thread-generation counter failed");
        }
        self.next_session_generation
    }

    /// Create a gateway with one default project.
    pub fn new(
        adapter: Arc<dyn HarnessAdapter + Send + Sync>,
        default_project: impl Into<String>,
        default_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new_with_factory(
            {
                let adapter = Arc::clone(&adapter);
                Arc::new(move |_vendor, _protocol| Arc::clone(&adapter))
            },
            default_project,
            default_dir,
        )
    }

    /// Create a gateway with per-(vendor, protocol) adapter selection.
    pub fn new_with_factory(
        adapter_factory: Arc<
            dyn Fn(AgentVendor, SessionProtocol) -> Arc<dyn HarnessAdapter + Send + Sync>
                + Send
                + Sync,
        >,
        default_project: impl Into<String>,
        default_dir: impl Into<PathBuf>,
    ) -> Self {
        let default_project = default_project.into();
        let mut projects = BTreeMap::new();
        projects.insert(default_project.clone(), default_dir.into());
        // Capacity covers a burst of answers + progress edits for one turn; SSE
        // subscribers that fall behind get a `Lagged` and the SSE handler emits
        // a reconnect hint (the SPA's `EventSource` then re-subscribes).
        let (events_broadcast, _) = tokio::sync::broadcast::channel(256);
        Self {
            adapter_factory,
            default_project,
            routing_path: None,
            state_root: None,
            routing_persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            capacity_admission_lock: Arc::new(tokio::sync::Mutex::new(())),
            next_sid_path: None,
            next_generation_path: None,
            next_scheduled_path: None,
            restore_pending: Vec::new(),
            detached: BTreeMap::new(),
            post_mortem_pending: Vec::new(),
            body_watch_notify: Arc::new(tokio::sync::Notify::new()),
            body_ends: Arc::new(std::sync::Mutex::new(HashMap::new())),
            projects,
            operator_chats: BTreeMap::new(),
            button_channels: BTreeSet::new(),
            thread_channels: BTreeSet::new(),
            next_session_presets: BTreeMap::new(),
            current_project: FocusRoutes::new(FocusScope::Conversation),
            current_session: FocusRoutes::new(FocusScope::Thread),
            sessions: BTreeMap::new(),
            next_session_generation: 0,
            rebuild_reservations: BTreeMap::new(),
            new_session_reservations: BTreeMap::new(),
            delegation_spawn_reservations: BTreeMap::new(),
            session_catalog: Arc::new(crate::session_catalog::SessionCatalog::default()),
            external_nodes: BTreeMap::new(),
            templates: Vec::new(),
            next_session: 0,
            next_scheduled: 0,
            scheduled_items: BTreeMap::new(),
            scheduled_firing: HashSet::new(),
            scheduled_notify: Arc::new(tokio::sync::Notify::new()),
            event_sink: None,
            events_broadcast,
            event_delivery_closing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            event_pumps: BTreeMap::new(),
            pending: Arc::new(tokio::sync::Mutex::new(
                crate::pending::PendingInteractions::new(),
            )),
            project_paths: None,
            reply_wait: gateway_reply_wait_duration(),
            config: None,
            progress_projection: None,
            im_reload_tx: None,
            spawn_claims: Arc::new(SpawnClaims::new()),
            principals: Arc::new(crate::principals::SessionPrincipals::new()),
            remote_host_proxy: None,
            local_vendor_availability_override: None,
            delegations: std::collections::HashMap::new(),
            delegation_watch_set: Arc::new(std::sync::RwLock::new(HashSet::new())),
            spawn_idem: crate::delegation::IdemCache::default(),
            dispatch_idem: crate::delegation::IdemCache::default(),
            delegation_tx: None,
            delegation_config_override: None,
            sessions_config_override: None,
            turn_heartbeat_interval: TURN_HEARTBEAT_INTERVAL,
            replay_grace: REPLAY_GRACE,
        }
    }

    /// Wire the daemon's IM-reload trigger (the daemon owns the reload task +
    /// the channel listeners). After this, [`request_im_reload`](Self::request_im_reload)
    /// signals that task to rebuild the credential-driven channels from
    /// `credentials.json`. The standalone / test path never calls this, so
    /// `request_im_reload` stays a safe no-op there.
    pub fn set_im_reload_trigger(&mut self, tx: tokio::sync::mpsc::Sender<()>) {
        self.im_reload_tx = Some(tx);
    }

    /// v0.8.24 Track D — install a remote-host proxy (tests use
    /// [`crate::remote_host::FakeRemoteHostProxy`]; production leaves this
    /// `None` and falls through to the HTTP probe default).
    pub fn set_remote_host_proxy(
        &mut self,
        proxy: std::sync::Arc<dyn crate::remote_host::RemoteHostProxy>,
    ) {
        self.remote_host_proxy = Some(proxy);
    }

    /// Signal the daemon to reload IM channels from `credentials.json`. Returns
    /// `false` if no daemon reload task is wired (standalone / test). Non-blocking
    /// (the reload task coalesces; a full buffer just means a reload is already
    /// pending, so a dropped extra signal is harmless).
    pub fn request_im_reload(&self) -> bool {
        self.im_reload_tx
            .as_ref()
            .map(|tx| tx.try_send(()).is_ok())
            .unwrap_or(false)
    }

    /// Enable async delivery of [`HarnessAdapter::events`] back to IM.
    ///
    /// When enabled, `handle_text` returns a quick submit ACK and the
    /// daemon sends later assistant/error events via this sink. Calling
    /// this after `enable_persistence` also re-subscribes restored
    /// sessions, which is the daemon-restart path.
    pub fn set_event_sink(&mut self, tx: tokio::sync::mpsc::UnboundedSender<GatewayEvent>) {
        // Wrap the IM/web mpsc with the always-present broadcast tee so every
        // emitted event also reaches per-session SSE subscribers (fix #2).
        self.event_sink = Some(GatewayEventSink {
            mpsc: tx,
            broadcast: self.events_broadcast.clone(),
            closing: Arc::clone(&self.event_delivery_closing),
        });
        let ids = self.sessions.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            self.spawn_event_pump(&id);
        }
    }

    /// The flag the daemon raises when it begins a clean stop, before it
    /// aborts the delivery consumer: from then on a closed delivery sink is
    /// shutdown, not an outage, so pumps that stop on it log at debug. Handed
    /// out so the daemon can raise it without taking the gateway lock.
    pub fn event_delivery_closing(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.event_delivery_closing)
    }

    /// v0.9.0 W2 (F2) — wire the sender the detached event pumps use to signal a
    /// completed child turn to the delegation notifier task. MUST be called
    /// BEFORE [`set_event_sink`](Self::set_event_sink) (which spawns the pumps)
    /// so every pump captures the sender. The matching [`Self::run_delegation_notifier`]
    /// owns the receiver + a gateway handle and delivers off the pump.
    pub fn set_delegation_notifier_tx(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<crate::delegation::DelegationPulse>,
    ) {
        self.delegation_tx = Some(tx);
    }

    /// Subscribe to the broadcast tee of every [`GatewayEvent`] this gateway
    /// emits (V0.8.6 — fix #2). The per-session web SSE handler filters the
    /// stream by [`GatewayEvent::sid`]. Works regardless of whether a delivery
    /// sink has been wired ([`set_event_sink`](Self::set_event_sink)); a fresh
    /// receiver only sees events emitted after it subscribes. Cheap: clones an
    /// existing broadcast `Sender` and registers a new `Receiver`.
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        self.events_broadcast.subscribe()
    }

    /// Publish an event that entered through the daemon-side MCP dispatcher
    /// rather than a harness event pump. Delivery still uses the dispatcher's
    /// shared mpsc exactly once; this adds only the per-session SSE twin.
    pub fn broadcast_external_event(&self, event: GatewayEvent) {
        let _ = self.events_broadcast.send(event);
    }

    /// Inject the shared pending-interaction registry (v0.8.5). The daemon
    /// hands the same `Arc` to the mcp.sock handler so D6 (W2) can register
    /// External-origin prompts there while the gateway resolves them on
    /// inbound — a single shared registry, two wiring points.
    pub fn set_pending(
        &mut self,
        pending: Arc<tokio::sync::Mutex<crate::pending::PendingInteractions>>,
    ) {
        self.pending = pending;
    }

    /// Override the paneless first-event wait (default:
    /// `gateway_reply_wait_duration`, i.e. `PATELE_IM_GATEWAY_REPLY_WAIT_MS`
    /// or 5ms). Lets a test widen the window for a deliberately slow adapter
    /// without touching the process environment.
    pub fn set_reply_wait(&mut self, wait: std::time::Duration) {
        self.reply_wait = wait;
    }

    /// Enable `/newproject <slug> <path>` by giving the gateway the path
    /// context it needs to scaffold + register a project. The daemon
    /// wires this; unit tests that don't create projects leave it unset
    /// (the command then reports it's unavailable).
    pub fn enable_project_creation(&mut self, paths: PatelePaths) {
        // Build the hot-reloaded config.yaml view: stat-on-read, re-parse only
        // when its mtime advances (pull-based; respects the "no file-watch"
        // red line). `/cd` resolves projects through this, so a project added
        // by `patele init` after startup is picked up without a daemon restart.
        let root = paths.root.clone();
        self.config = Some(HotConfig::new(
            patele_core::config::config_path(&root),
            move || patele_core::config::load(&root),
        ));
        self.progress_projection = Some(crate::progress_projection::ProgressProjection::new(
            paths.clone(),
        ));
        self.project_paths = Some(paths);
    }

    /// Clone the daemon's shared progress projection when path context exists.
    pub fn progress_projection(
        &self,
    ) -> Option<Arc<crate::progress_projection::ProgressProjection>> {
        self.progress_projection.clone()
    }

    /// Load and persist gateway routing + the session-id counter under
    /// `patele_root` (`<root>/state/gateway/routing.json` +
    /// `<root>/state/sessions/next-sid`). Session content is NOT persisted here
    /// — it lives in each session's `meta.json` (the v0.8.21 Wave-2 SoT); this
    /// only restores the per-chat focus + the live-set, then cold-start rebuilds
    /// those sessions from their meta.json (async, via
    /// [`reconcile_restored_sessions_shared`](Self::reconcile_restored_sessions_shared)).
    ///
    /// The daemon uses this for spawn-on-demand continuity across restarts.
    /// Unit tests keep the default in-memory mode (or pass a tempdir root).
    pub fn enable_persistence(&mut self, patele_root: impl Into<PathBuf>) -> Result<()> {
        let root = patele_root.into();
        self.routing_path = Some(crate::routing_state_path_in(&root));
        self.state_root = Some(root.clone());
        self.next_sid_path = Some(crate::next_sid_path_in(&root));
        self.next_generation_path = Some(crate::next_generation_path_in(&root));
        self.next_scheduled_path = Some(
            root.join("state")
                .join("scheduled")
                .join("next-scheduled-id"),
        );
        self.load_state()?;
        self.load_scheduled_state();
        Ok(())
    }

    /// v0.8.21 Wave-2 — compute the (sync, no-`.await`) plan to rebuild a
    /// session from its `meta.json`: resolve the model (lenient — a rebuild must
    /// not fail because the role file was later deleted), mint a FRESH cto-gate
    /// secret (the old one died with the prior process; the re-spawned child's
    /// env gets this one, so pane-env and the gate map stay in lockstep at a new
    /// value), and select the adapter. The caller then `spawn_for_plan` (the
    /// slow await) + `apply_rebuilt_session` (insert + pump).
    fn plan_session_rebuild(
        &mut self,
        slug: &str,
        cwd: PathBuf,
        meta: &SessionMeta,
        reply_to: &ChatKey,
    ) -> Result<MetaRebuildPlan> {
        // Every rebuild path funnels through here (cold-start restore, `/use`
        // resume, external adopt), so the "patele never drives an external
        // node" line is drawn once: a rebuild would spawn a NEW vendor process
        // wearing a hand-started agent's sid and identity. A takeover is a real
        // transition — flip `managed_by` first, then rebuild.
        if meta.managed_by == patele_harness::execution::session_meta::ManagedBy::External {
            anyhow::bail!(
                "session {} is a hand-started agent that enrolled with patele (external); \
                 patele holds no thread for it and cannot re-spawn one in its place",
                meta.sid
            );
        }
        // One sid, one body (2026-08-19): never plan a second body while the
        // sid's recorded body is provably alive. Every rebuild path funnels
        // through here, so the rule is drawn once — a body that outlived the
        // previous daemon is registered as DETACHED and the caller sees a
        // typed error (queue behind it / report it), never a silent twin.
        let post_mortem = match self.gate_session_body(&meta.sid, slug, &cwd, meta)? {
            BodyGate::Clear => None,
            BodyGate::PostMortem(body) => Some(body),
        };
        let (host, wire_slug) = self.ensure_session_host_binding(slug, &meta.host)?;
        let role_detail = ensure_role_exists(&cwd, &meta.role).ok().flatten();
        // Both tuning axes, one precedence — see `respawn_tuning`.
        let (model_id, effort) = respawn_tuning(
            &cwd,
            &meta.sid,
            RespawnModel::Replay {
                role_detail: role_detail.as_ref(),
            },
            &RespawnMetaTuning::from_meta(meta),
        );
        let owner = self
            .tenant_project_owner(slug)
            .or_else(|| ChatKey::from_identity(&meta.owner))
            .unwrap_or_else(|| canonical_owner(reply_to));
        // Empty role ⇒ roleless: fall back to sid so @handle addressing stays
        // unique + non-empty (mirrors start_session / switch_current_role).
        let handle = if meta.role.is_empty() {
            meta.sid.clone()
        } else {
            meta.role.clone()
        };
        // Same contract as a fresh plan: the secret has to verify while the
        // vendor is spawning, not only once the rebuilt session is applied.
        let rebuild_secret = patele_core::session_secret::mint();
        // A resume re-mints the principal, so the face facts are BACKFILLED
        // from `meta.json` here — that file is the restart-surviving audit
        // copy of what the spawn decided (P1-1: the face is a principal
        // property; nothing downstream reads meta to answer `tools/list`).
        self.principals.reserve(
            &meta.sid,
            &rebuild_secret,
            crate::principals::PrincipalFacts {
                slug: slug.to_string(),
                role: meta.role.clone(),
                depth: meta.delegation_depth,
                tool_face: meta.tool_face.clone(),
                parent_sid: meta.parent_sid.clone(),
            },
        );
        let generation = self.next_live_generation();
        self.rebuild_reservations
            .insert(meta.sid.clone(), generation);
        Ok(MetaRebuildPlan {
            generation,
            sid: meta.sid.clone(),
            slug: slug.to_string(),
            role: meta.role.clone(),
            vendor: meta.vendor,
            protocol: meta.protocol,
            host,
            wire_slug,
            permission_mode: meta.permission_mode,
            parent_sid: meta.parent_sid.clone(),
            delegation_depth: meta.delegation_depth,
            tool_face: meta.tool_face.clone(),
            owner,
            handle,
            model_id,
            effort,
            mode: meta.mode.clone(),
            secret: rebuild_secret,
            cwd,
            adapter: (self.adapter_factory)(meta.vendor, meta.protocol),
            post_mortem,
            patele_root: self.project_paths.as_ref().map(|p| p.root.clone()),
            remote_proxy: self.remote_host_proxy.clone(),
        })
    }

    /// Cold-start the planned thread via the resume ladder (deterministic vendor
    /// uuid → `--resume`, so the Anthropic conversation resumes from transcript).
    /// The SLOW await — the batch-restore path runs this OUTSIDE the gateway lock.
    ///
    /// v0.9.0 W3 (G10, safety-critical) — a non-local `plan.host` is
    /// RE-GATED here, right before the spawn: online + registered on that
    /// satellite → `SpawnCtx::remote` carries the exec-bridge target;
    /// offline / unregistered / unknown → `Err`, and the caller (every
    /// rebuild path funnels through this one function) must leave the
    /// session stopped — NEVER silently respawn it locally.
    async fn spawn_for_plan(plan: &MetaRebuildPlan) -> Result<ThreadHandle, HarnessError> {
        let remote = crate::remote_host::regate_remote_host(
            plan.patele_root.as_deref(),
            &plan.host,
            &plan.wire_slug,
            plan.vendor,
            plan.protocol,
            plan.remote_proxy.as_ref(),
        )
        .await
        .map_err(|e| HarnessError::SpawnFailed(format!("remote host re-gate: {e:#}")))?;
        plan.adapter
            .start_thread(
                &AgentSpecBrief {
                    role: plan.role.clone(),
                },
                &SpawnCtx {
                    generation: plan.generation,
                    slug: plan.slug.clone(),
                    sid: plan.sid.clone(),
                    owner: plan.owner.identity(),
                    cwd: plan.cwd.clone(),
                    project_dir: plan.cwd.clone(),
                    extra_args: vec![],
                    model_id: plan.model_id.clone(),
                    effort: plan.effort.clone(),
                    mode: plan.mode.clone(),
                    permission_mode: plan.permission_mode,
                    secret: plan.secret.clone(),
                    remote,
                },
            )
            .await
    }

    /// Admit the rebuilt session into the live map and start its event
    /// pump. `reply_to` is where this session's async turn answers route.
    async fn apply_rebuilt_session(
        &mut self,
        plan: MetaRebuildPlan,
        thread: ThreadHandle,
        reply_to: ChatKey,
        capacity_checked: bool,
    ) -> Result<()> {
        let sid = plan.sid.clone();
        let post_mortem = plan
            .post_mortem
            .clone()
            .map(|body| (plan.slug.clone(), plan.cwd.clone(), body));
        let reservation_matches = self
            .rebuild_reservations
            .get(&sid)
            .is_some_and(|generation| *generation == plan.generation);
        if !reservation_matches || self.sessions.contains_key(&sid) {
            let adapter = Arc::clone(&plan.adapter);
            tokio::spawn(async move {
                let _ = adapter.close_thread(&thread).await;
            });
            return Err(GatewayRequestError::SessionGenerationConflict(sid).into());
        }
        self.rebuild_reservations.remove(&sid);
        if !capacity_checked {
            let excluded = self.live_capacity_exclusions(&sid, plan.parent_sid.as_deref());
            self.ensure_live_capacity(&excluded).await;
        }
        // Rebuilt session is live: full authority, same secret.
        self.principals.promote(
            &sid,
            &plan.secret,
            crate::principals::PrincipalFacts {
                slug: plan.slug.clone(),
                role: plan.role.clone(),
                depth: plan.delegation_depth,
                tool_face: plan.tool_face.clone(),
                parent_sid: plan.parent_sid.clone(),
            },
        );
        let generation = plan.generation;
        self.rekey_vendor_uuid(&sid, &plan.cwd, &thread);
        self.sessions.insert(
            sid.clone(),
            GatewaySession {
                generation,
                id: plan.sid,
                owner: plan.owner,
                project: plan.slug,
                role: plan.role,
                vendor: plan.vendor,
                protocol: plan.protocol,
                host: plan.host,
                permission_mode: plan.permission_mode,
                secret: plan.secret,
                handle: plan.handle,
                thread,
                adapter: plan.adapter,
                visible_events: Arc::new(AtomicU64::new(0)),
                activity_events: Arc::new(AtomicU64::new(0)),
                reply_to: Arc::new(std::sync::Mutex::new(reply_to)),
                pending_reaction: Arc::new(std::sync::Mutex::new(None)),
                turn_started_at: Arc::new(std::sync::Mutex::new(None)),
                steered_this_turn: Arc::new(AtomicBool::new(false)),
                tool_face_primed: Arc::new(AtomicBool::new(false)),
                resident_since: Instant::now(),
                last_event_at: Arc::new(std::sync::Mutex::new(None)),
                latest_activity: Arc::new(std::sync::Mutex::new(None)),
                watched_turn: Arc::new(std::sync::Mutex::new(None)),
                turn_origins: Arc::new(std::sync::Mutex::new(TurnOrigins::default())),
                parent_sid: plan.parent_sid,
                delegation_depth: plan.delegation_depth,
            },
        );
        self.spawn_event_pump(&sid);
        // Every resume/rebuild path funnels through here, so the "a session
        // being driven again is no longer stopped" rule is written ONCE.
        self.clear_explicit_stop(&sid);
        if let Some((slug, cwd, body)) = post_mortem {
            // The previous body exited unobserved: let the watcher recover
            // what it said (vendor record) and report it — AFTER the session
            // is live again, so the report lands on a driveable session.
            self.post_mortem_pending
                .push((sid.clone(), slug, cwd, body));
            self.body_watch_notify.notify_one();
        }
        Ok(())
    }

    /// v0.8.21 Wave-2 — cold-start rebuild a live [`GatewaySession`] from its
    /// persisted `meta.json` (the session SoT), holding the gateway lock across
    /// the spawn (the scope on-demand `/use`/web resume already takes).
    /// Does NOT touch `current_session` routing or persist — each caller owns
    /// that. The SINGLE rebuild core (`plan` + `spawn` + `apply`) shared by
    /// `/use`/web cold-resume ([`resume_stopped_session`](Self::resume_stopped_session))
    /// and the batch restore (which instead spawns outside the lock).
    async fn rebuild_session_from_meta(
        &mut self,
        slug: &str,
        cwd: PathBuf,
        meta: &SessionMeta,
        reply_to: ChatKey,
    ) -> Result<()> {
        let plan = self.plan_session_rebuild(slug, cwd, meta, &reply_to)?;
        let thread = match Self::spawn_for_plan(&plan).await {
            Ok(thread) => thread,
            Err(err) => {
                self.forget_principal(&plan.sid);
                return Err(err.into());
            }
        };
        self.apply_rebuilt_session(plan, thread, reply_to, false)
            .await
    }

    /// Drop `current_session` routes pointing at a GONE or foreign session.
    ///
    /// "Gone" means the sid can no longer be driven at all — an unknown sid, a
    /// hand-started external node, or a session the user explicitly stopped.
    /// Being merely non-resident is NOT gone: a released session (and a
    /// detached body) keeps its chat's focus, because the next message resumes
    /// exactly that sid. The ownership check also scrubs routes persisted by an
    /// older buggy agent that bound a tenant project's sid to the admin
    /// web chat.
    fn drop_dead_session_routes(&self) {
        let mut memo = ProjectPrincipalMemo::new();
        self.current_session
            .retain(|chat, sid| self.focus_route_is_addressable(chat, sid, &mut memo));
    }

    /// Can `chat` still address `sid` — i.e. is this focus route worth keeping?
    ///
    /// The single definition of a route's validity, shared by
    /// [`Self::drop_dead_session_routes`] (which prunes) and `load_state`
    /// (which, when a pre-fix `routing.json` collapses two rows onto one chat,
    /// must not pick a route the very next prune would delete while a valid
    /// alternative sat beside it).
    fn focus_route_is_addressable(
        &self,
        chat: &ChatKey,
        sid: &str,
        memo: &mut ProjectPrincipalMemo,
    ) -> bool {
        // A detached body is still this chat's session — it comes back
        // (rebuilt by sid) the moment the body exits; keep the focus.
        if self.detached.contains_key(sid) {
            return true;
        }
        if let Some(session) = self.sessions.get(sid) {
            return self.chat_can_access_with(chat, session, memo);
        }
        // RELEASED (not resident, not stopped): the session is real, its
        // transcript is on disk, and the next message resumes THAT sid.
        // Dropping the focus here is what made an idle release — or a
        // restart — silently mint a brand-new session on the chat's next
        // plain message.
        self.find_meta_for_sid(sid)
            .map(|(slug, _dir, meta)| {
                meta.is_resumable()
                    && self.project_owner_visible_with(chat, &slug, &meta.owner, memo)
            })
            .unwrap_or(false)
    }

    /// Cold-start RECONCILE of the sessions that were resident at last persist
    /// (stashed in `restore_pending` by `load_state`) — it deliberately spawns
    /// NOTHING.
    ///
    /// The old shape re-spawned a vendor process for every sid that had been
    /// live, on the theory that a restart should restore the fleet. It didn't
    /// buy what it looked like it bought: spawning never touches the model, so
    /// there is no prompt cache to keep warm, no context to preserve (that
    /// lives in the vendor's transcript, replayed by `--resume`) and nothing a
    /// user can observe — only N vendor processes (≈300 MB each for pi)
    /// standing by in case someone types. Resume-by-sid already covers the
    /// real need: the first message to a session pays ~1–2 s of startup and
    /// gets the SAME conversation back.
    ///
    /// What the pass still does, per pending sid: run the body gate, which
    /// registers a body that outlived the previous daemon as DETACHED (the
    /// watcher owns it from there — never a twin, never a kill) and queues a
    /// post-mortem for a stale body record so an unobserved turn is still
    /// recovered and reported. Then routes to a genuinely gone session are
    /// scrubbed and routing is re-persisted. (The `&mut self` form is used by
    /// tests; the daemon uses the `_shared` form.)
    pub async fn reconcile_restored_sessions(&mut self) {
        let pending = std::mem::take(&mut self.restore_pending);
        for sid in pending {
            self.reconcile_one(&sid);
        }
        self.drop_dead_session_routes();
        if let Err(err) = self.persist_routing() {
            tracing::warn!(error = %err, "patele-im: failed to persist restored routing");
        }
    }

    /// [`Self::reconcile_restored_sessions`] for the daemon: one brief lock per
    /// sid instead of one long one, so a concurrent web `POST /sessions` never
    /// waits behind the whole boot pass.
    pub async fn reconcile_restored_sessions_shared(gateway: Arc<tokio::sync::Mutex<Self>>) {
        let pending = {
            let mut g = gateway.lock().await;
            std::mem::take(&mut g.restore_pending)
        };
        for sid in pending {
            gateway.lock().await.reconcile_one(&sid);
        }
        let g = gateway.lock().await;
        g.drop_dead_session_routes();
        if let Err(err) = g.persist_routing() {
            tracing::warn!(error = %err, "patele-im: failed to persist restored routing");
        }
    }

    /// Reconcile ONE previously-resident sid against reality: does it have a
    /// body still running from before the restart? Sync — no spawn, no `.await`.
    fn reconcile_one(&mut self, sid: &str) {
        if self.sessions.contains_key(sid) {
            return;
        }
        let Ok((slug, cwd, meta)) = self.find_meta_for_sid(sid) else {
            tracing::warn!(session = %sid, "patele-im: reconcile skipped; no meta.json found");
            return;
        };
        // An external node's process is not patele's, and an explicitly
        // stopped session is finished: neither has a body patele should adopt.
        if !meta.is_resumable() {
            return;
        }
        match self.gate_session_body(sid, &slug, &cwd, &meta) {
            Ok(BodyGate::Clear) => {}
            Ok(BodyGate::PostMortem(body)) => {
                // The previous body exited unobserved: let the watcher recover
                // what it said (from the vendor's own record) and report it.
                self.post_mortem_pending
                    .push((sid.to_string(), slug, cwd, body));
                self.body_watch_notify.notify_one();
            }
            Err(_) => {
                // The typed detached refusal — `gate_session_body` already
                // registered the body and woke the watcher.
                tracing::info!(
                    session = %sid,
                    "patele-im: session body from before the restart is still running (watched, not duplicated)"
                );
            }
        }
    }

    // ──────────────────── one sid, one body (2026-08-19) ────────────────────
    //
    // A session's identity is its sid; its BODY is the vendor process that
    // carries it right now. The daemon that spawned a stdio body owns its
    // pipes, so a body that outlives that daemon (graceful stop left it
    // finishing its turn; a crash orphaned it) is alive but unobservable.
    // The old restore assumed "every child died with me" and spawned a second
    // body for every sid — two processes per sid writing into one working
    // tree (2026-08-19 incident). These methods hold the one rule instead:
    // never spawn a body for a sid whose recorded body is provably alive;
    // wait for it, recover what it said, then rebuild by sid.

    /// The body gate — called by `plan_session_rebuild` (every rebuild path)
    /// BEFORE any reservation. A live body registers the sid as DETACHED and
    /// refuses with [`GatewayRequestError::SessionBodyDetached`]; a stale
    /// record (body gone) is cleared and reported for post-mortem recovery;
    /// no record lets the rebuild through.
    fn gate_session_body(
        &mut self,
        sid: &str,
        slug: &str,
        cwd: &Path,
        meta: &SessionMeta,
    ) -> Result<BodyGate, GatewayRequestError> {
        if let Some(detached) = self.detached.get(sid) {
            // Still tracked: even if the body died a moment ago, the watcher
            // owns that transition (it recovers + rebuilds + drains), so the
            // caller queues behind it rather than racing the watcher.
            return Err(detached.error());
        }
        match session_body::probe(cwd, sid) {
            BodyProbe::Absent => Ok(BodyGate::Clear),
            BodyProbe::Gone(body) => {
                session_body::clear(cwd, sid);
                Ok(BodyGate::PostMortem(body))
            }
            BodyProbe::Alive(body) => {
                let detached =
                    self.register_detached_body(sid, slug, cwd, body, meta, "daemon_restart");
                Err(detached.error())
            }
        }
    }

    /// Track a live body this daemon is not driving: remember it, re-arm the
    /// principal its process is still calling `/mcp` with (the bearer baked
    /// into the session's own `mcp.json`), record the lifecycle, and wake the
    /// watcher.
    fn register_detached_body(
        &mut self,
        sid: &str,
        slug: &str,
        cwd: &Path,
        body: SessionBody,
        meta: &SessionMeta,
        reason: &'static str,
    ) -> DetachedBody {
        if let Some(secret) =
            patele_harness::execution::mcp_config::read_session_mcp_secret(cwd, sid)
        {
            // Same backfill as a resume: the body predates this daemon, so
            // `meta.json` is the only record of what face it was hired with.
            self.principals.promote(
                sid,
                &secret,
                crate::principals::PrincipalFacts {
                    slug: slug.to_string(),
                    role: meta.role.clone(),
                    depth: meta.delegation_depth,
                    tool_face: meta.tool_face.clone(),
                    parent_sid: meta.parent_sid.clone(),
                },
            );
        }
        let detached = DetachedBody {
            sid: sid.to_string(),
            slug: slug.to_string(),
            cwd: cwd.to_path_buf(),
            body,
            since: chrono::Utc::now(),
            reason,
            ending: None,
        };
        tracing::info!(
            session = %sid,
            slug = %slug,
            pid = detached.body.pid,
            reason,
            "patele-im: session body detached — alive from before this daemon; watched, not duplicated"
        );
        self.append_progress_event(
            slug,
            patele_harness::execution::progress_bridge::build_session_body_detached_event(
                sid,
                slug,
                reason,
                Some(detached.body.pid),
                None,
            ),
        );
        self.emit_session_lifecycle(sid, slug, "detached", reason);
        self.detached.insert(sid.to_string(), detached.clone());
        self.body_watch_notify.notify_one();
        detached
    }

    /// Append one durable progress event for `slug` off the hot path.
    fn append_progress_event(&self, slug: &str, event: serde_json::Value) {
        let Some(paths) = self.project_paths.as_ref() else {
            return;
        };
        let path = paths.progress_jsonl(slug);
        let slug = slug.to_string();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = patele_core::progress::append_event(&path, &event) {
                tracing::warn!(%slug, %error, "patele-im: failed to append progress event");
            }
        });
    }

    /// Broadcast a `session_lifecycle` frame (live web surfaces; no IM
    /// delivery). The durable twin is the progress event the caller appends.
    fn emit_session_lifecycle(&self, sid: &str, slug: &str, state: &str, reason: &str) {
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!(
                "session-{state}-{sid}-{}",
                chrono::Utc::now().timestamp_millis()
            ),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: format!("session {state}: {sid}"),
            kind: GatewayEventKind::SessionLifecycle {
                state: state.to_string(),
                reason: reason.to_string(),
            },
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: Some(slug.to_string()),
        });
    }

    /// The sessions whose body is alive but not driven by this daemon.
    pub fn detached_bodies(&self) -> Vec<DetachedBody> {
        self.detached.values().cloned().collect()
    }

    /// True while `sid`'s body from before a restart is still running.
    pub fn is_session_detached(&self, sid: &str) -> bool {
        self.detached.contains_key(sid)
    }

    /// Daemon shutdown: let go of every live local body WITHOUT stopping it.
    /// Stdio bodies get stdin EOF (idle ones exit by themselves, busy ones
    /// finish their turn); their body records stay on disk so the next daemon
    /// finds them instead of spawning twins. Records the lifecycle for the
    /// busy ones and returns what each adapter reported.
    pub async fn detach_all_bodies_for_shutdown(&mut self) -> Vec<(String, DetachOutcome)> {
        let targets: Vec<(
            String,
            String,
            Arc<dyn HarnessAdapter + Send + Sync>,
            ThreadHandle,
        )> = self
            .sessions
            .values()
            .map(|s| {
                (
                    s.id.clone(),
                    s.project.clone(),
                    Arc::clone(&s.adapter),
                    s.thread.clone(),
                )
            })
            .collect();
        let mut outcomes = Vec::with_capacity(targets.len());
        for (sid, slug, adapter, thread) in targets {
            let outcome = match adapter.detach_thread(&thread).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(session = %sid, %error, "patele-im: detach_thread failed at shutdown");
                    DetachOutcome::NotApplicable
                }
            };
            if let DetachOutcome::Detached { pid, in_flight } = &outcome {
                self.append_progress_event(
                    &slug,
                    patele_harness::execution::progress_bridge::build_session_body_detached_event(
                        &sid,
                        &slug,
                        "daemon_shutdown",
                        *pid,
                        Some(*in_flight),
                    ),
                );
            }
            outcomes.push((sid, outcome));
        }
        let busy: Vec<&str> = outcomes
            .iter()
            .filter_map(|(sid, o)| match o {
                DetachOutcome::Detached {
                    in_flight: true, ..
                } => Some(sid.as_str()),
                _ => None,
            })
            .collect();
        tracing::info!(
            detached = outcomes
                .iter()
                .filter(|(_, o)| matches!(o, DetachOutcome::Detached { .. }))
                .count(),
            mid_turn = ?busy,
            "patele-im: shutdown let the session bodies go (not killed); the next `patele start` \
             waits for any mid-turn body and recovers what it said"
        );
        outcomes
    }

    /// An EXPLICIT user stop of a detached body (`/stop`, `agent_stop`,
    /// project stop): SIGTERM → grace → SIGKILL, then forget it. Returns
    /// `Ok(true)` when `sid` was detached and is now stopped; `Ok(false)` when
    /// `sid` was not detached (the caller continues with its own path).
    pub(crate) async fn stop_detached_body(&mut self, sid: &str) -> Result<bool> {
        let Some(detached) = self.detached.remove(sid) else {
            return Ok(false);
        };
        // What an earlier end of this body left running belongs to the
        // incarnation the stop ends; never report it for a later one.
        if let Ok(mut map) = self.body_ends.lock() {
            map.remove(sid);
        }
        self.principals.forget(sid);
        let body = detached.body.clone();
        let sid_owned = sid.to_string();
        let stopped = tokio::task::spawn_blocking(move || {
            session_body::terminate(&body, &sid_owned, std::time::Duration::from_secs(5))
        })
        .await
        .context("join body terminate")??;
        session_body::clear(&detached.cwd, sid);
        self.append_progress_event(
            &detached.slug,
            patele_harness::execution::progress_bridge::build_session_body_exited_event(
                sid,
                &detached.slug,
                "stopped",
                detached.body.pid,
                false,
            ),
        );
        self.emit_session_lifecycle(sid, &detached.slug, "stopped", "user");
        self.current_session.retain_values(|v| v != sid);
        self.persist_routing()?;
        tracing::info!(session = %sid, pid = detached.body.pid, stopped, "patele-im: detached body stopped by user");
        Ok(true)
    }

    /// An EXPLICIT user `/interrupt` of a detached body: end the PROCESS, keep
    /// the SESSION. Returns `Ok(true)` when `sid` was detached (its process is
    /// now being ended); `Ok(false)` when `sid` was not detached.
    ///
    /// The `&mut` door (IM commands, buttons) cannot drop the gateway lock, so
    /// the kill runs on its own task and wakes the watcher when done; nothing
    /// waits on it under the lock. The REST door awaits it off the lock
    /// instead ([`Self::end_detached_body_shared`]).
    pub(crate) fn end_detached_body(&mut self, sid: &str) -> bool {
        self.settle_body_ends();
        let Some(detached) = self.detached.get_mut(sid) else {
            return false;
        };
        if detached.ending.is_some() {
            return true;
        }
        detached.ending = Some("interrupted");
        let body = detached.body.clone();
        let sid_owned = sid.to_string();
        let notify = Arc::clone(&self.body_watch_notify);
        let ends = Arc::clone(&self.body_ends);
        let token = Self::start_body_end(&ends, sid);
        tokio::spawn(async move {
            // A failure is handed over as `Failed`: the next reader lifts the
            // mark, or every later /interrupt would be a no-op and a natural
            // exit would be recorded as interrupted.
            if let Err(error) =
                Self::end_body_process(body, sid_owned.clone(), "interrupted", ends, token).await
            {
                tracing::warn!(session = %sid_owned, %error, "patele-im: could not end a detached body on interrupt");
            }
            notify.notify_one();
        });
        tracing::info!(session = %sid, "patele-im: ending a detached body on user interrupt; it resumes by sid");
        true
    }

    async fn body_end_in_progress(gateway: &Arc<tokio::sync::Mutex<Self>>, sid: &str) -> bool {
        let g = gateway.lock().await;
        g.body_ends
            .lock()
            .map(|map| matches!(map.get(sid), Some(BodyEnd::InProgress { .. })))
            .unwrap_or(false)
    }

    /// How long a kill may stay `InProgress` before its hand-over is treated
    /// as lost (a kill takes at most the SIGTERM grace plus the SIGKILL wait).
    const BODY_END_STALE: std::time::Duration = std::time::Duration::from_secs(30);

    /// Mark a kill of `sid`'s body as started; returns its token.
    fn start_body_end(ends: &Arc<std::sync::Mutex<HashMap<String, BodyEnd>>>, sid: &str) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        Self::set_body_end(
            ends,
            sid,
            BodyEnd::InProgress {
                token,
                since: Instant::now(),
            },
        );
        token
    }

    fn set_body_end(
        ends: &Arc<std::sync::Mutex<HashMap<String, BodyEnd>>>,
        sid: &str,
        end: BodyEnd,
    ) {
        if let Ok(mut map) = ends.lock() {
            map.insert(sid.to_string(), end);
        }
    }

    /// Lift the mark of every body whose end FAILED (handed over by a kill
    /// task), so it is watched — and interruptible — again. Called by every
    /// reader of the mark before it trusts it.
    fn settle_body_ends(&mut self) {
        let failed: Vec<String> = match self.body_ends.lock() {
            Ok(mut map) => {
                let failed: Vec<String> = map
                    .iter()
                    .filter(|(_, end)| match end {
                        BodyEnd::Failed => true,
                        // A hand-over that never came is a failed end.
                        BodyEnd::InProgress { since, .. } => {
                            since.elapsed() >= Self::BODY_END_STALE
                        }
                        BodyEnd::Ended(_) => false,
                    })
                    .map(|(sid, _)| sid.clone())
                    .collect();
                for sid in &failed {
                    map.remove(sid);
                }
                failed
            }
            Err(_) => return,
        };
        for sid in failed {
            if let Some(detached) = self.detached.get_mut(&sid) {
                if detached.ending != Some("stopping") {
                    detached.ending = None;
                }
            }
        }
    }

    /// How long a body is given to exit on SIGTERM before its group is
    /// SIGKILLed (an explicit stop).
    const TERMINATE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

    /// End one detached body off the lock: a stop ends its whole group
    /// ([`session_body::terminate`]); anything that keeps the session ends
    /// only the process ([`session_body::kill_body`]). The caller has set the
    /// sid's entry in `ends` to `InProgress`; this hands the outcome over in
    /// the same entry — `Ended` with what it left running, or `Failed`.
    async fn end_body_process(
        body: SessionBody,
        sid: String,
        why: &'static str,
        ends: Arc<std::sync::Mutex<HashMap<String, BodyEnd>>>,
        token: u64,
    ) -> Result<()> {
        let outcome = Self::run_body_end(body, &sid, why).await;
        // Only this kill's own entry: a stale or superseded kill must not
        // leave a result for a later incarnation of the sid.
        if let Ok(mut map) = ends.lock() {
            if matches!(map.get(&sid), Some(BodyEnd::InProgress { token: t, .. }) if *t == token) {
                map.insert(
                    sid.clone(),
                    match &outcome {
                        Ok(left) => BodyEnd::Ended(left.clone()),
                        Err(_) => BodyEnd::Failed,
                    },
                );
            }
        }
        outcome.map(|_| ())
    }

    async fn run_body_end(
        body: SessionBody,
        sid: &str,
        why: &'static str,
    ) -> Result<Vec<session_body::Orphan>> {
        let pid = body.pid;
        #[cfg(test)]
        if tests::FAIL_BODY_END_PIDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&pid)
        {
            return Err(anyhow!("test: ending body pid {pid} failed"));
        }
        #[cfg(test)]
        if tests::SLOW_BODY_END_PIDS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&pid)
        {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        let sid_for_task = sid.to_string();
        let left = tokio::task::spawn_blocking(move || {
            if why == "stopping" {
                session_body::terminate(&body, &sid_for_task, Self::TERMINATE_GRACE)
                    .map(|gone| gone.then(Vec::new))
            } else {
                session_body::kill_body(&body, &sid_for_task)
            }
        })
        .await
        .context("join body end")??;
        left.ok_or_else(|| anyhow!("{sid}'s process (pid {pid}) is still alive after SIGKILL"))
    }

    /// End a detached body's process OFF the gateway lock, marking the entry
    /// with `why` first (see [`DetachedBody::ending`]). `Ok(false)` when `sid`
    /// is not detached, or when another end already owns it; `Err` when the
    /// process outlived the kill (the mark is cleared and the body stays
    /// watched).
    ///
    /// An existing mark is never overwritten, except by a stop: the watcher
    /// decides off the lock, so it can reach here after a user's `/stop` (or
    /// `/interrupt`) already marked the body, and relabelling that end would
    /// let the watcher rebuild a session the user just stopped.
    pub async fn end_detached_body_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        why: &'static str,
    ) -> Result<bool> {
        let (body, ends, token) = {
            let mut g = gateway.lock().await;
            g.settle_body_ends();
            let ends = Arc::clone(&g.body_ends);
            let Some(detached) = g.detached.get_mut(sid) else {
                return Ok(false);
            };
            match detached.ending {
                None => {}
                Some(current) if why == "stopping" && current != "stopping" => {}
                Some(_) => return Ok(false),
            }
            detached.ending = Some(why);
            let body = detached.body.clone();
            let token = Self::start_body_end(&ends, sid);
            (body, ends, token)
        };
        // The kill and its hand-over run on their own task: a caller that
        // goes away mid-kill (a web client disconnecting drops this future)
        // must not leave the hand-over unwritten and the sid stuck.
        let ended = tokio::spawn(Self::end_body_process(
            body,
            sid.to_string(),
            why,
            ends,
            token,
        ))
        .await
        .unwrap_or_else(|join| Err(anyhow!("body end task failed: {join}")));
        let mut g = gateway.lock().await;
        if ended.is_err() {
            g.settle_body_ends();
        }
        g.body_watch_notify.notify_one();
        ended.map(|()| true)
    }

    /// `/interrupt` for a caller holding the shared handle (the REST route):
    /// a detached body is ended off the lock and its error is reported as it
    /// is; a live session is interrupted as [`Self::interrupt_session`] does.
    pub async fn interrupt_session_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Result<()> {
        if Self::end_detached_body_shared(gateway, sid, "interrupted").await? {
            return Ok(());
        }
        gateway.lock().await.interrupt_session(sid).await
    }

    /// Queue a turn behind a detached body (the session is not driveable
    /// until its body exits): the text goes into the session's file-backed
    /// FIFO, which the watcher drains the moment the rebuilt session is live.
    /// Returns the receipt line the caller shows and the synthetic turn id.
    fn queue_behind_detached_body(
        &self,
        sid: &str,
        text: &str,
        reply_to: &ChatKey,
        literal: bool,
        intent: TurnIntent,
        request_id: Option<&str>,
    ) -> Result<(String, String)> {
        let Some(detached) = self.detached.get(sid) else {
            return Err(anyhow!("session {sid} is not detached"));
        };
        // The identity rides WITH the line: this is the only place a dispatched
        // task outlives its submit call, and a stop that cannot say whose a
        // retained line is can only ever give a count (issue #197 E).
        crate::pending_turns::enqueue_pending_turn(
            &detached.cwd,
            sid,
            text,
            Some(reply_to.channel.clone()),
            literal,
            intent.pending(),
            request_id.map(str::to_string),
        )?;
        let queued = crate::pending_turns::pending_turn_count(&detached.cwd, sid);
        let since = detached.since.to_rfc3339();
        let receipt = format!(
            "⏳ {sid}'s process from before patele restarted is still running (body pid {}, \
             unobserved since {}): a turn it was finishing, or background tasks it started. Your \
             message is queued (#{queued}). Once that process has gone quiet patele ends it \
             and resumes {sid} on the same context with your message; background processes \
             it started keep running and are listed then. `/interrupt {sid}` does that now; \
             `/stop {sid}` ends the session and that process with its background processes.",
            detached.body.pid, since
        );
        Ok((receipt, format!("queued-behind-body:{sid}:{queued}")))
    }

    /// Wall-clock cadence of the body watcher between wake-ups.
    const BODY_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

    /// The body watcher — the daemon's ONLY mover of detached sids. Every
    /// tick (or on wake): re-verify each detached body against the OS; a body
    /// that exited is recovered (what it said, from the vendor's own record),
    /// reported (reply target + delegation parent), rebuilt by sid, and its
    /// queued turns drained. Post-mortems for bodies found already gone at
    /// rebuild time run here too. Never returns.
    pub async fn run_body_watcher(gateway: Arc<tokio::sync::Mutex<Self>>) {
        let notify = Arc::clone(&gateway.lock().await.body_watch_notify);
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Self::BODY_WATCH_INTERVAL) => {}
                _ = notify.notified() => {}
            }
            Self::body_watch_tick(&gateway).await;
        }
    }

    /// One pass of the body watcher (what [`Self::run_body_watcher`] does per
    /// wake-up): post-mortems first, then every detached body re-verified.
    /// Public so a test — or a daemon that wants to flush before reporting —
    /// can drive it deterministically.
    pub async fn body_watch_tick(gateway: &Arc<tokio::sync::Mutex<Self>>) {
        let (detached, post_mortems) = {
            let mut g = gateway.lock().await;
            g.settle_body_ends();
            (
                g.detached.values().cloned().collect::<Vec<_>>(),
                std::mem::take(&mut g.post_mortem_pending),
            )
        };
        // Each body under its own containment: the batch was taken off the
        // gateway, so one panicking post-mortem must not drop the rest of it.
        for (sid, slug, cwd, body) in post_mortems {
            crate::supervise::contain_panic(
                "body watcher",
                &sid,
                Self::recover_and_report_shared(
                    gateway,
                    &sid,
                    &slug,
                    &cwd,
                    body.pid,
                    "exited",
                    &[],
                ),
            )
            .await;
        }
        for d in detached {
            let sid = d.sid.clone();
            crate::supervise::contain_panic("body watcher", &sid, async {
                // A stop owns its body's end.
                if d.ending == Some("stopping") {
                    return;
                }
                // A kill patele is carrying out has not handed over yet: what
                // it left running must be in the report, so wait for it.
                if Self::body_end_in_progress(gateway, &d.sid).await {
                    return;
                }
                // Off the lock: a pure OS probe.
                if session_body::body_is_alive(&d.body, &d.sid) {
                    // An interrupt still being carried out does not suspend the
                    // bound: if that kill failed, the bound is what still ends it.
                    let Some(bound) = Self::detached_wait_bound(gateway, &d).await else {
                        return;
                    };
                    tracing::info!(session = %d.sid, pid = d.body.pid, bound, "patele-im: ending a detached body a queued turn is waiting on; resuming by sid");
                    match Self::end_detached_body_shared(gateway, &d.sid, bound).await {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(error) => {
                            tracing::warn!(session = %d.sid, pid = d.body.pid, %error, "patele-im: could not end a detached body; still waiting for it");
                            return;
                        }
                    }
                }
                let reason = d.ending.unwrap_or("exited");
                let reason = {
                    // The mark may have been set after the snapshot.
                    let g = gateway.lock().await;
                    g.detached
                        .get(&d.sid)
                        .and_then(|current| current.ending)
                        .unwrap_or(reason)
                };
                if reason == "stopping" {
                    return;
                }
                Self::on_detached_body_exited_shared(gateway, d, reason).await;
            })
            .await;
        }
    }

    /// How long a detached body's record must stay silent, with its last turn
    /// ended, before a queued turn stops waiting for it.
    const DETACHED_IDLE_QUIET: std::time::Duration = std::time::Duration::from_secs(30);

    /// How long a detached body's record may stay silent with a turn still
    /// open before a queued turn stops waiting for it. Long on purpose: a
    /// foreground tool call writes nothing until it returns (pi's Bash tool
    /// caps a call at 10 minutes), and a subagent's writes are counted too.
    const DETACHED_STALL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

    /// The bound on waiting behind a detached body. `Some(reason)` when the
    /// watcher should end the body's process now so the queued turns reach
    /// the same sid; `None` to keep waiting.
    ///
    /// Policy (docs-local issue #211): only a turn queued for the sid ends the
    /// wait — a body nobody is waiting on is left alone (its background work,
    /// say a job scheduled for later, runs to its end). Then:
    /// - `ended_idle`: the vendor record says the last turn ended and it has been
    ///   silent for [`Self::DETACHED_IDLE_QUIET`]. The process is alive only for
    ///   background tasks; it can never take the queued turn itself.
    /// - `ended_stalled`: a turn is still open but the record has been silent for
    ///   [`Self::DETACHED_STALL`] (or, with no readable record, the body has
    ///   been detached that long).
    ///
    /// A body that is mid-turn and still writing keeps today's wait: it will
    /// finish and exit. Ending the process is not ending the session (AGENTS.md
    /// §三): sid, ledger and focus routes stay, and the queued turns are
    /// delivered on the same context.
    async fn detached_wait_bound(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        d: &DetachedBody,
    ) -> Option<&'static str> {
        if crate::pending_turns::pending_turn_count(&d.cwd, &d.sid) == 0 {
            return None;
        }
        let meta = patele_harness::read_session_meta(&d.cwd, &d.sid).ok()?;
        let adapter = {
            let g = gateway.lock().await;
            (g.adapter_factory)(meta.vendor, meta.protocol)
        };
        let activity = adapter
            .detached_activity(&UnobservedTurnCtx {
                sid: d.sid.clone(),
                slug: d.slug.clone(),
                cwd: d.cwd.clone(),
                vendor_uuid: meta.vendor_uuid.clone(),
                observed_until: chrono::Utc::now(),
                last_observed_assistant: None,
            })
            .await;
        let quiet_for = match activity {
            Some(a) if a.turn_ended && a.quiet_for >= Self::DETACHED_IDLE_QUIET => {
                return Some("ended_idle")
            }
            Some(a) => a.quiet_for,
            None => (chrono::Utc::now() - d.since).to_std().unwrap_or_default(),
        };
        (quiet_for >= Self::DETACHED_STALL).then_some("ended_stalled")
    }

    /// A detached body exited on its own: forget it, recover + report what it
    /// said, rebuild the session by sid, drain the turns that queued behind it.
    async fn on_detached_body_exited_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        d: DetachedBody,
        reason: &str,
    ) {
        let mut orphans = {
            let mut g = gateway.lock().await;
            // A user stop that marked the body after the watcher read its
            // mark owns the end from here.
            if g.detached.get(&d.sid).and_then(|current| current.ending) == Some("stopping") {
                return;
            }
            // Take the kill's hand-over in the same breath as the entry; a
            // kill that has not handed over yet is waited for (next tick).
            let end = match g.body_ends.lock() {
                Ok(mut map) => match map.get(&d.sid) {
                    Some(BodyEnd::InProgress { .. }) => return,
                    _ => map.remove(&d.sid),
                },
                Err(_) => None,
            };
            if g.detached.remove(&d.sid).is_none() {
                // Stopped by a user between the snapshot and now.
                return;
            }
            session_body::clear(&d.cwd, &d.sid);
            match end {
                Some(BodyEnd::Ended(left)) => left,
                _ => Vec::new(),
            }
        };
        tracing::info!(session = %d.sid, pid = d.body.pid, "patele-im: detached body exited; recovering + rebuilding by sid");
        // Re-verify by start time: a pid reused since the kill is not ours.
        orphans.retain(session_body::Orphan::still_running);
        Self::recover_and_report_shared(
            gateway, &d.sid, &d.slug, &d.cwd, d.body.pid, reason, &orphans,
        )
        .await;
        if !orphans.is_empty() {
            // The user's work outlived the process patele ended: say where
            // it is, so a port it holds is not a mystery to anyone.
            let g = gateway.lock().await;
            if let Ok(meta) = patele_harness::read_session_meta(&d.cwd, &d.sid) {
                let reply_to = g.owner_reply_target_for_meta(&d.slug, &meta);
                let list = orphans
                    .iter()
                    .map(|o| format!("pid {} `{}`", o.pid, o.cmd))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sid = &d.sid;
                g.emit_user_signal(GatewayEvent {
                    interim: false,
                    id: format!(
                        "gateway-orphans-{sid}-{}",
                        chrono::Utc::now().timestamp_millis()
                    ),
                    channel: reply_to.channel.clone(),
                    chat_id: reply_to.chat_id.clone(),
                    thread_ts: reply_to.thread.clone(),
                    content: format!(
                        "ℹ️ {sid}'s old process was ended; what it started is still running, \
                         unattended: {list}. patele does not stop these — the resumed {sid} \
                         does not know about them."
                    ),
                    kind: GatewayEventKind::Answer,
                    attachments: Vec::new(),
                    options: Vec::new(),
                    status: None,
                    sid: Some(sid.clone()),
                    slug: Some(d.slug.clone()),
                });
            }
        }
        let failure = Self::rebuild_one_shared(gateway, &d.sid).await;
        let mut g = gateway.lock().await;
        if g.sessions.contains_key(&d.sid) {
            g.emit_session_lifecycle(&d.sid, &d.slug, "resumed", "body_exited");
            if let Err(error) = g.persist_routing() {
                tracing::warn!(%error, "patele-im: persist routing after body exit failed");
            }
            g.drain_and_dispatch_pending_turns(&d.sid).await;
        } else if let Some(error) = failure {
            // The process is gone but the session did not come back: whoever
            // was promised it would must hear why. A human's queued turns stay
            // in the FIFO and go out, in order, ahead of the next message that
            // reaches this sid (see `submit_resolved`). A delegated task is
            // withdrawn instead and its parent told so below: the parent's own
            // retry is then the only run of it, never a second, late one.
            let withdrawn = crate::pending_turns::withdraw_delegated_turns(&d.cwd, &d.sid)
                .unwrap_or_else(|error| {
                    tracing::warn!(session = %d.sid, %error, "pending_turns: could not withdraw delegated tasks");
                    Vec::new()
                });
            let queued = crate::pending_turns::pending_turn_count(&d.cwd, &d.sid);
            let Ok(meta) = patele_harness::read_session_meta(&d.cwd, &d.sid) else {
                return;
            };
            let reply_to = g.owner_reply_target_for_meta(&d.slug, &meta);
            let sid = &d.sid;
            g.emit_user_signal(GatewayEvent {
                interim: false,
                id: format!(
                    "gateway-resume-failed-{sid}-{}",
                    chrono::Utc::now().timestamp_millis()
                ),
                channel: reply_to.channel.clone(),
                chat_id: reply_to.chat_id.clone(),
                thread_ts: reply_to.thread.clone(),
                content: format!(
                    "⚠️ {sid}'s old process has ended, but {sid} could not be resumed: {error}. \
                     {queued} queued message(s) are kept and go out ahead of the next message \
                     to {sid} once a resume succeeds; if it keeps failing, `/new` starts a \
                     fresh session."
                ),
                kind: GatewayEventKind::Answer,
                attachments: Vec::new(),
                options: Vec::new(),
                status: None,
                sid: Some(sid.clone()),
                slug: Some(d.slug.clone()),
            });
            // A delegation parent waiting on a task queued here would wait
            // forever: answer it through the normal completion path, as an
            // honest failure. Its task line was withdrawn above.
            let answer = (
                withdrawn,
                meta.vendor,
                meta.host.clone(),
                meta.turn_count,
                error,
            );
            drop(g);
            let (withdrawn, vendor, host, turn, error) = answer;
            Self::answer_withdrawn_requests(gateway, &d.sid, withdrawn, vendor, host, turn, &error)
                .await;
        }
    }

    /// Answer the parents of delegated tasks that were withdrawn because
    /// `sid` could not be resumed: a terminal failure each parent receives
    /// through the ordinary completion path — bound to a turn of its own, so
    /// the delivery is matched by identity, durable, deduplicated across a
    /// restart, and submitted to the parent the way any completion is (a live
    /// parent is steered, a released one gets the pending FIFO and a resume).
    async fn answer_withdrawn_requests(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        request_ids: Vec<String>,
        vendor: AgentVendor,
        host: String,
        turn: u64,
        error: &str,
    ) {
        if request_ids.is_empty() {
            return;
        }
        let exec_turn_id = format!(
            "{sid}-resume-failed-{}",
            chrono::Utc::now().timestamp_millis()
        );
        {
            let claim = Self::claim_delegation_store(gateway, sid).await;
            let bound = {
                let mut g = gateway.lock().await;
                let Some(mirror) = g.delegations.get_mut(sid) else {
                    return;
                };
                let mut bound = 0;
                for request_id in &request_ids {
                    if let Some(request) = mirror.store.get_mut(request_id) {
                        if !request.state.is_terminal() {
                            request.turn_id = Some(exec_turn_id.clone());
                            request.state = patele_harness::RequestState::Submitted;
                            bound += 1;
                        }
                    }
                }
                bound
            };
            if bound == 0 {
                return;
            }
            if let Err(error) = Self::persist_delegation_store(gateway, &claim).await {
                tracing::warn!(session = %sid, %error, "patele-im: withdrawn tasks' binding is not durable; a restart re-reads them as outstanding");
            }
        }
        Self::deliver_delegation_signal_shared(
            Arc::clone(gateway),
            crate::delegation::DelegationSignal {
                child_sid: sid.to_string(),
                turn_id: exec_turn_id.clone(),
                exec_turn_id: Some(exec_turn_id.clone()),
                tail: format!(
                    "{sid} could not be resumed after its old process ended: {error}. \
                     The task was withdrawn and did not run; send it again to retry."
                ),
                vendor,
                host,
                boundary: true,
                continuation: patele_harness::TurnContinuation::Settled,
                vendor_error: true,
                interim_notes: 0,
                covered_turns: vec![exec_turn_id],
                context_pct: None,
                turn,
                error_kind: Some("resume_failed".to_string()),
                conclusion: None,
            },
        )
        .await;
    }

    /// Recover what `sid`'s body said while unobserved (vendor record via the
    /// adapter), then report it exactly where the live path would have: the
    /// turns mirror, the session's reply target, the delegation parent. When
    /// nothing can be recovered but a prompt was left unanswered, say so
    /// honestly instead of leaving a hole. Returns whether an answer was
    /// recovered.
    async fn recover_and_report_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        slug: &str,
        cwd: &Path,
        pid: u32,
        reason: &str,
        orphans: &[session_body::Orphan],
    ) -> bool {
        let exited_event = |recovered: bool| {
            let mut event =
                patele_harness::execution::progress_bridge::build_session_body_exited_event(
                    sid, slug, reason, pid, recovered,
                );
            if !orphans.is_empty() {
                event["orphans"] = serde_json::json!(orphans);
            }
            event
        };
        // IO off the lock: the mirror tells us where observation stopped.
        let turns =
            patele_harness::execution::turns_mirror::read_all_turns(cwd, sid).unwrap_or_default();
        let Ok(mut meta) = patele_harness::read_session_meta(cwd, sid) else {
            return false;
        };
        let observed_until = turns
            .last()
            .map(|t| t.ts)
            .or_else(|| {
                chrono::DateTime::parse_from_rfc3339(&meta.created_at)
                    .ok()
                    .map(|t| t.with_timezone(&chrono::Utc))
            })
            .unwrap_or_else(chrono::Utc::now);
        let last_observed_assistant = turns
            .iter()
            .rev()
            .find(|t| !t.assistant.is_empty())
            .map(|t| t.assistant.clone());
        // A trailing user-only row = a prompt patele delivered but never saw
        // answered: the turn that ran unobserved.
        let open_prompt = turns
            .last()
            .filter(|t| t.assistant.is_empty() && t.outcome.is_none() && !t.user.is_empty())
            .map(|t| t.user.clone());
        let (adapter, reply_to, delegation_tx) = {
            let g = gateway.lock().await;
            let adapter = (g.adapter_factory)(meta.vendor, meta.protocol);
            let reply_to = g
                .sessions
                .get(sid)
                .and_then(|s| s.reply_to.lock().ok().map(|c| c.clone()))
                .unwrap_or_else(|| g.owner_reply_target_for_meta(slug, &meta));
            (adapter, reply_to, g.delegation_tx.clone())
        };
        let recovered = adapter
            .recover_unobserved_turn(&UnobservedTurnCtx {
                sid: sid.to_string(),
                slug: slug.to_string(),
                cwd: cwd.to_path_buf(),
                vendor_uuid: meta.vendor_uuid.clone(),
                observed_until,
                last_observed_assistant,
            })
            .await;
        if recovered.is_none() && open_prompt.is_none() {
            // Nothing ran unobserved (an idle body) — nothing to report, and
            // the lifecycle row still closes the detached window.
            let g = gateway.lock().await;
            g.append_progress_event(slug, exited_event(false));
            return false;
        }
        let now = chrono::Utc::now();
        let turn_id = format!("{sid}-recovered-{}", now.timestamp_millis());
        let (text, record, content, vendor_error) = match recovered.as_ref() {
            Some(turn) => (
                turn.assistant.clone(),
                patele_harness::execution::turns_mirror::TurnRecord {
                    exec_turn_id: None,
                    turn_id: turn_id.clone(),
                    ts: now,
                    vendor: vendor_str(meta.vendor).to_string(),
                    role: meta.role.clone(),
                    user: String::new(),
                    assistant: turn.assistant.clone(),
                    usage: turn.usage.clone(),
                    status: None,
                    tool_calls: Vec::new(),
                    attachments: Vec::new(),
                    outcome: None,
                    error_kind: None,
                    error: None,
                    conclusion: turn.conclusion.clone(),
                    continues_exec_turn: None,
                },
                format!(
                    "↩️ {sid} {}; its answer was recovered from the vendor's own record:\n\n{}",
                    unobserved_end_phrase(reason),
                    turn.assistant
                ),
                false,
            ),
            None => {
                let note = match reason {
                    "interrupted" | "ended_idle" | "ended_stalled" => format!(
                        "⚠️ {sid}'s process from before patele restarted was ended ({}) before \
                         its answer could be recovered. The session's own context is intact — \
                         it resumes now; ask it what it did.",
                        if reason == "interrupted" {
                            "by /interrupt"
                        } else {
                            "a message was waiting and it had gone quiet"
                        }
                    ),
                    _ => format!(
                        "⚠️ {sid}'s turn ended while patele was restarting and its answer could \
                         not be recovered (the vendor keeps no record patele may read). The \
                         session's own context is intact — send a follow-up and it will report \
                         what it did."
                    ),
                };
                (
                    note.clone(),
                    patele_harness::execution::turns_mirror::TurnRecord {
                        exec_turn_id: None,
                        turn_id: turn_id.clone(),
                        ts: now,
                        vendor: vendor_str(meta.vendor).to_string(),
                        role: meta.role.clone(),
                        user: String::new(),
                        assistant: String::new(),
                        usage: serde_json::Value::Null,
                        status: None,
                        tool_calls: Vec::new(),
                        attachments: Vec::new(),
                        outcome: Some("unobserved".to_string()),
                        error_kind: Some("body_unobserved".to_string()),
                        error: Some(note),
                        conclusion: None,
                        continues_exec_turn: None,
                    },
                    String::new(),
                    true,
                )
            }
        };
        let content = if content.is_empty() {
            text.clone()
        } else {
            content
        };
        if let Err(error) = patele_harness::execution::turns_mirror::append_turn(cwd, sid, &record)
        {
            tracing::warn!(session = %sid, %error, "patele-im: failed to mirror the recovered turn");
        }
        if recovered.is_some() {
            meta.turn_count = meta.turn_count.saturating_add(1);
            meta.last_active = now.to_rfc3339();
            if let Some(usage) = recovered.as_ref().map(|t| &t.usage) {
                let total: u64 = [
                    "input_tokens",
                    "output_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                ]
                .iter()
                .filter_map(|k| usage.get(*k).and_then(|v| v.as_u64()))
                .sum();
                if total > 0 {
                    meta.tokens_total = Some(meta.tokens_total.unwrap_or(0) + total);
                }
            }
        }
        {
            let g = gateway.lock().await;
            if let Err(error) = g.persist_session_meta(cwd, &meta) {
                tracing::warn!(session = %sid, %error, "patele-im: failed to persist meta after recovery");
            }
            g.append_progress_event(slug, exited_event(recovered.is_some()));
            g.emit_user_signal(GatewayEvent {
                interim: false,
                id: format!("gateway-recovered-{turn_id}"),
                channel: reply_to.channel.clone(),
                chat_id: reply_to.chat_id.clone(),
                thread_ts: reply_to.thread.clone(),
                content,
                kind: GatewayEventKind::Answer,
                attachments: Vec::new(),
                options: Vec::new(),
                status: None,
                sid: Some(sid.to_string()),
                slug: Some(slug.to_string()),
            });
        }
        // The delegation parent (if any) gets its completion notification from
        // the same boundary signal the live pump would have sent — it must not
        // keep waiting on a turn that already ended.
        if let Some(dtx) = delegation_tx {
            let _ = dtx.send(crate::delegation::DelegationPulse::Signal(
                crate::delegation::DelegationSignal {
                    child_sid: sid.to_string(),
                    turn_id: turn_id.clone(),
                    // A turn this daemon never watched: the vendor transcript has
                    // no execution id patele ever bound a request to, so the
                    // delivery resolves only requests never observed executing.
                    exec_turn_id: None,
                    tail: text,
                    vendor: meta.vendor,
                    host: meta.host.clone(),
                    boundary: true,
                    // A body that exited holds nothing that can wake it: this
                    // is the end of whatever it was doing.
                    continuation: patele_harness::TurnContinuation::Settled,
                    vendor_error,
                    interim_notes: 0,
                    covered_turns: vec![turn_id],
                    context_pct: None,
                    turn: meta.turn_count,
                    error_kind: record.error_kind.clone(),
                    conclusion: recovered.as_ref().and_then(|turn| turn.conclusion.clone()),
                },
            ));
        }
        tracing::info!(session = %sid, recovered = recovered.is_some(), "patele-im: unobserved turn reported");
        recovered.is_some()
    }

    /// Rebuild ONE sid from its meta.json with the lock held only around the
    /// plan and the apply (the spawn runs unlocked) — used by the body watcher
    /// after a detached body exits, so its queued turns land on a live session.
    /// A typed detached refusal is an info (the watcher keeps it); anything
    /// else warns. Boot no longer calls this: see
    /// [`Self::reconcile_restored_sessions`] for why a restart spawns nothing.
    async fn rebuild_one_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Option<String> {
        let plan_and_reply = {
            let mut g = gateway.lock().await;
            if g.sessions.contains_key(sid) {
                return None;
            } else {
                match g.find_meta_for_sid(sid) {
                    Ok((slug, cwd, meta)) => {
                        let reply_to = g.owner_reply_target_for_meta(&slug, &meta);
                        match g.plan_session_rebuild(&slug, cwd, &meta, &reply_to) {
                            Ok(plan) => (plan, reply_to),
                            Err(err) if is_body_detached_error(&err) => {
                                tracing::info!(
                                    session = %sid,
                                    "patele-im: restore deferred; the session's body from before the restart is still running (watched, not duplicated)"
                                );
                                return None;
                            }
                            Err(err) => {
                                tracing::warn!(session = %sid, error = %err, "patele-im: restore skipped; project host binding changed");
                                return Some(format!("{err:#}"));
                            }
                        }
                    }
                    Err(_) => {
                        tracing::warn!(session = %sid, "patele-im: restore skipped; no meta.json found");
                        return Some("its meta.json is missing".to_string());
                    }
                }
            }
        };
        let (plan, reply_to) = plan_and_reply;
        // Spawn OUTSIDE the lock — the slow part.
        match Self::spawn_for_plan(&plan).await {
            Ok(thread) => {
                if let Err(err) = gateway
                    .lock()
                    .await
                    .apply_rebuilt_session(plan, thread, reply_to, false)
                    .await
                {
                    tracing::warn!(session = %sid, error = %err, "patele-im: stale restored session discarded");
                    return Some(format!("{err:#}"));
                }
                None
            }
            Err(err) => {
                let sid_owned = plan.sid.clone();
                gateway.lock().await.forget_principal(&sid_owned);
                tracing::warn!(
                    session = %sid_owned,
                    error = %err,
                    "patele-im: restored gateway session rebuild failed; left for on-demand resume"
                );
                Some(format!("{err:#}"))
            }
        }
    }

    /// Register or update a project root addressable by `/cd <slug>`.
    pub fn register_project(&mut self, slug: impl Into<String>, dir: impl Into<PathBuf>) {
        self.projects.insert(slug.into(), dir.into());
    }

    /// Dynamically load one project from `config.yaml` into the in-memory map
    /// if it is missing. The map is otherwise a startup-time snapshot (+ bot
    /// templates + `/newproject`), so a project registered by `patele init`
    /// *after* the daemon started would be invisible to `/cd` ("unknown
    /// project") even though the project list reads the config registry live.
    /// This lazily syncs the gateway with the registry — the source of truth —
    /// on demand, so no daemon restart is needed to pick up a fresh project.
    /// No-op when `project_paths` isn't wired (unit tests) or the slug isn't
    /// registered.
    fn ensure_project_loaded(&mut self, slug: &str) {
        if self.projects.contains_key(slug) {
            return;
        }
        // config.yaml is canonical. Read the hot-reloaded config (re-parsed
        // only on mtime change); resolve before touching self.projects so the
        // borrow on self.config is released first.
        if let Some(entry) = self
            .config
            .as_ref()
            .and_then(|c| c.get().ok())
            .and_then(|cfg| cfg.projects.iter().find(|p| p.slug == slug).cloned())
        {
            self.projects.insert(slug.to_string(), entry.path);
            return;
        }
        // Legacy fallback: a project dir under projects_root with an on-disk
        // state.json that is not yet in config.yaml. `collect_projects` lists
        // it (so `visible_project_slugs` shows it), and `/cd` must load it too
        // — otherwise a listed project is unselectable ("unknown project").
        if let Some(paths) = &self.project_paths {
            if patele_core::ProjectState::load(&paths.project_state(slug)).is_ok() {
                self.projects
                    .insert(slug.to_string(), paths.project_dir(slug));
            }
        }
    }

    /// Resolve the project-owned execution binding from the daemon catalog.
    /// Unregistered in-memory test/legacy projects remain local; serde-defaulted
    /// old entries also normalize to local. Only `wire_slug` crosses the host
    /// transport boundary — all daemon state stays keyed by `slug`.
    fn project_host_binding(&self, slug: &str) -> Result<(String, String)> {
        let entry = if let Some(config) = &self.config {
            let config = config
                .get()
                .with_context(|| format!("load project host binding for `{slug}`"))?;
            config
                .projects
                .iter()
                .find(|entry| entry.slug == slug)
                .cloned()
        } else if let Some(paths) = &self.project_paths {
            patele_core::config::lookup_project(&paths.root, slug)
                .with_context(|| format!("load project host binding for `{slug}`"))?
        } else {
            None
        };
        let Some(entry) = entry else {
            return Ok((patele_core::LOCAL_HOST.to_string(), slug.to_string()));
        };
        let host = if entry.host.trim().is_empty() {
            patele_core::LOCAL_HOST.to_string()
        } else {
            entry.host
        };
        let wire_slug = if host == patele_core::LOCAL_HOST {
            slug.to_string()
        } else {
            entry.remote_slug.unwrap_or_else(|| slug.to_string())
        };
        Ok((host, wire_slug))
    }

    /// v0.10 T1 — the execution host bound to a project (sync, no shellout),
    /// for the `agent` availability pre-check. Any resolve miss → the
    /// local host (the overwhelming common case). Read-only, holds no
    /// `.await`.
    pub(crate) fn project_bound_host(&self, slug: &str) -> String {
        self.project_host_binding(slug)
            .map(|(host, _wire)| host)
            .unwrap_or_else(|_| patele_core::LOCAL_HOST.to_string())
    }

    /// The working tree of a project the daemon has loaded, if any. Card H
    /// reads it to find `<project>/.patele/hooks/pre-agent`: the in-memory map
    /// is the daemon's own view of where a project lives (config-synced), so a
    /// hook is looked up in exactly the tree its sessions run in.
    pub(crate) fn project_dir_for(&self, slug: &str) -> Option<PathBuf> {
        self.projects.get(slug).cloned()
    }

    /// Return the injected local availability snapshot, when present. The
    /// caller probes live when this is `None`.
    pub(crate) fn local_vendor_availability_override(
        &self,
    ) -> Option<Vec<patele_core::VendorAvailability>> {
        self.local_vendor_availability_override.clone()
    }

    /// Test-only local capability injection. Lib tests cannot mutate the
    /// process environment safely because they share one test process.
    #[cfg(test)]
    pub(crate) fn set_local_vendor_availability_for_tests(
        &mut self,
        availability: Vec<patele_core::VendorAvailability>,
    ) {
        self.local_vendor_availability_override = Some(availability);
    }

    /// v0.10 T1 — a satellite host's last control-channel agent report for the
    /// `agent` availability discovery: `(online, heartbeat_age_secs,
    /// agents)`. `None` when the daemon has no home / registry, or the host is
    /// not registered (the caller then does not block — the existing
    /// offline/unknown-host gate in `prepare_host_for_spawn` owns those). Reads
    /// the on-disk registry (a quick fs read, like `prepare_host_for_spawn`);
    /// holds no `.await`.
    pub(crate) fn satellite_agent_snapshot(
        &self,
        host: &str,
    ) -> Option<(bool, u64, Vec<patele_core::HostAgentReport>)> {
        let root = self.project_paths.as_ref().map(|p| p.root.as_path())?;
        let reg =
            patele_core::HostRegistry::load(&patele_core::host_registry::registry_path_in(root))
                .ok()?;
        let rec = reg.get(host)?;
        let online = rec.is_online(patele_core::DEFAULT_HEARTBEAT_TTL_SECS);
        let age = patele_core::now_unix().saturating_sub(rec.last_heartbeat_unix);
        Some((online, age, rec.agents.clone()))
    }

    fn ensure_session_host_binding(
        &self,
        slug: &str,
        session_host: &str,
    ) -> Result<(String, String)> {
        let (host, wire_slug) = self.project_host_binding(slug)?;
        let session_host = if session_host.trim().is_empty() {
            patele_core::LOCAL_HOST
        } else {
            session_host
        };
        if session_host != host {
            return Err(anyhow!(
                "project host binding changed from `{session_host}` to `{host}`; start a new session"
            ));
        }
        Ok((host, wire_slug))
    }

    /// Register a persisted bot as a spawn-on-demand gateway session template.
    pub fn register_bot_template(
        &mut self,
        bot: &BotRegistration,
        project_dir: impl Into<PathBuf>,
    ) {
        self.register_project(bot.workflow_slug.clone(), project_dir);
        let template = GatewayRouteTemplate {
            channel: bot.im_platform.clone(),
            chat_id: bot.im_chat_id.clone(),
            project: bot.workflow_slug.clone(),
            role: bot.role.clone(),
            vendor: bot.vendor,
            handle: bot.effective_handle().to_string(),
        };
        if let Some(existing) = self.templates.iter_mut().find(|entry| {
            entry.channel == template.channel
                && entry.chat_id == template.chat_id
                && entry.project == template.project
                && entry.role == template.role
        }) {
            *existing = template;
        } else {
            self.templates.push(template);
        }
    }

    /// Commands that MUST enter through [`Self::handle_message_shared`]: they
    /// take a per-child claim, which is impossible from inside a
    /// `&mut Gateway` (the claim is always taken before the gateway lock).
    /// The daemon asks this so a `/stop` never reaches the inline path.
    pub fn inbound_needs_shared_entry(text: &str) -> bool {
        matches!(
            text.split_whitespace().next(),
            Some("/stop" | "/delete" | "/account")
        ) || Self::is_status_command(text)
    }

    /// A button that stands for a command needing the shared entry (an
    /// `act:` click on `/account <n>` or `/status`) enters through it too.
    pub fn selection_needs_shared_entry(selection: Option<&ChoiceReply>) -> bool {
        selection
            .and_then(|reply| reply.data.strip_prefix("act:"))
            .and_then(button_action_command)
            .is_some_and(|command| Self::inbound_needs_shared_entry(&command))
    }

    /// `/status` — routed through the shared entry so its account-usage asks
    /// run without the gateway lock (#234).
    fn is_status_command(text: &str) -> bool {
        text.split_whitespace().next() == Some("/status")
    }

    /// True when `text` is one of the gateway-owned slash commands.
    pub fn is_gateway_command(text: &str) -> bool {
        match text.split_whitespace().next() {
            Some(first) => GATEWAY_COMMANDS.iter().any(|c| c.name == first),
            None => false,
        }
    }

    /// True when this chat (this THREAD, on a channel that threads sessions)
    /// already has a current gateway session. `user_id` is the caller's
    /// sender, not part of the focus identity (see `ChatKey::focus_key`) —
    /// the chat's session is the chat's, whoever spoke.
    pub fn has_current_session(
        &self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        thread: Option<&str>,
    ) -> bool {
        self.current_session
            .contains(&ChatKey::new(channel, chat_id, user_id).with_thread(thread))
    }

    /// Route one inbound text message and return outbound replies. Thin
    /// wrapper over [`handle_message`](Self::handle_message) with no
    /// attachments — preserves the historic call shape for tests and
    /// non-Telegram callers.
    pub async fn handle_text(
        &mut self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        text: &str,
    ) -> Result<Vec<String>> {
        self.handle_message(channel, chat_id, user_id, None, "", text, &[], None)
            .await
    }

    /// Route one inbound message (text + optional attachments) and return
    /// outbound replies. V0.8.4 P2a: when `attachments` is non-empty, the
    /// submitted turn text is wrapped in a `<channel …>` tag naming each
    /// file's on-disk path, so the agent `Read`s it — the load-bearing
    /// Read convention is taught by the daemon's MCP server instructions
    /// (the `initialize` response, on whichever transport the session holds).
    ///
    /// `thread` is the platform thread the message was posted in, passed ONLY
    /// by a channel that gives every session its own thread
    /// ([`crate::transport::Channel::session_threads`]); everyone else passes
    /// `None` and routes exactly as a single stream. With a thread, session
    /// focus (implicit spawn, `/use`, `/new`, `@handle`, nav buttons) is that
    /// thread's own, while the project and ownership stay the conversation's.
    // v0.8.5 D3 added the `selection` arg (inbound option click); the
    // per-field inbound signature is the established shape (same as the
    // daemon's `deliver_progress`), so allow the arg count.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_message(
        &mut self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        thread: Option<&str>,
        message_id: &str,
        text: &str,
        attachments: &[ChannelAttachment],
        selection: Option<&ChoiceReply>,
    ) -> Result<Vec<String>> {
        let chat = ChatKey::new(channel, chat_id, user_id).with_thread(thread);
        // An `act:` button stands for a command the user could have typed
        // (`button_action_command`): run it exactly as typed, in this chat.
        if let Some(action) = selection.and_then(|reply| reply.data.strip_prefix("act:")) {
            if action == "preset" {
                // Single-vendor fork: there is no harness to pick — the pi
                // model list IS the whole picker.
                self.emit_model_picker(&chat, vendor_str(AgentVendor::Pi));
                return Ok(Vec::new());
            }
            if let Some(vendor) = action.strip_prefix("preset:") {
                // A stale keyboard from a multi-vendor build can still carry
                // another vendor's button: answer honestly, never dead-end.
                return match parse_vendor(vendor) {
                    Ok(_) => {
                        self.emit_model_picker(&chat, vendor);
                        Ok(Vec::new())
                    }
                    Err(error) => Ok(vec![error.to_string()]),
                };
            }
            if let Some(spec) = action.strip_prefix("effort:") {
                let (vendor, model) = split_vendor_model(spec);
                return match parse_vendor(vendor) {
                    Ok(_) => {
                        self.emit_effort_picker(&chat, vendor, model);
                        Ok(Vec::new())
                    }
                    Err(error) => Ok(vec![error.to_string()]),
                };
            }
            let Some(command) = button_action_command(action) else {
                return Ok(vec![format!("unknown action: {action}")]);
            };
            let needs_session = matches!(command.as_str(), "/model" | "/interrupt");
            if needs_session && !self.current_session.contains(&chat) {
                return Ok(vec![
                    "这里现在没有会话 —— 发一条消息就会新建一个".to_string()
                ]);
            }
            return Box::pin(self.handle_message(
                channel,
                chat_id,
                user_id,
                thread,
                message_id,
                &command,
                &[],
                None,
            ))
            .await;
        }
        // (v0.8.5 D3) An inbound option click (Telegram callback / web chip)
        // resolves the session's pending choice — never treated as text.
        if let Some(reply) = selection {
            // A `nav:` callback is a self-describing project/session SWITCH
            // button (it carries the target directly — `nav:cd:<slug>` /
            // `nav:use:<sid>` — with no pending-registry token), so it is
            // resolved here, before the token-keyed choice path.
            if let Some(nav) = reply.data.strip_prefix("nav:") {
                return self.resolve_nav_selection(&chat, nav).await;
            }
            return self.resolve_selection(&chat, &reply.data).await;
        }
        // (v0.8.5 D3) A bare number is a short-reply to a pending choice, but
        // only when one is outstanding for the current session; otherwise
        // it's ordinary text for the agent.
        if let Some(n) = numeric_choice(text) {
            if self.has_pending_for_current(&chat).await {
                return self.resolve_numeric(&chat, n).await;
            }
        }
        // Commands parse on the raw text; attachments don't apply to them.
        if text.split_whitespace().next() == Some("/inbox") && !attachments.is_empty() {
            return Err(anyhow!(
                "/inbox scheduled messages do not support files or skills"
            ));
        }
        if let Some(reply) = self.preset_next_session(&chat, text)? {
            return Ok(self.reply_with_next_step(&chat, reply, Some(NextStep::Preset)));
        }
        if let Some(reply) = self.handle_command(&chat, text).await? {
            // Owner req — teach the next step (`command_next_step`): buttons
            // where the channel renders them, else a footer line. IM only — the
            // web console navigates by GUI and reaches commands via
            // `submit_web_sid` in production, so it never gets either.
            let step = command_next_step(text.split_whitespace().next().unwrap_or(""));
            return Ok(self.reply_with_next_step(&chat, reply, step));
        }
        // A gateway command may handle itself ENTIRELY via the event sink and
        // return no inline reply — a project / session picker delivered as
        // text + inline buttons (`/projects`, `/sessions`). It must NOT fall
        // through to `submit_to_current` below, where its `/command` text
        // would be shipped to the agent verbatim.
        if Self::is_gateway_command(text) {
            return Ok(Vec::new());
        }
        if let Some((handle, payload)) = crate::router::parse_first_mention(text) {
            if let Some(session_id) = self.session_by_handle(&chat, &handle) {
                self.focus_session(&chat, session_id);
                if payload.is_empty() && attachments.is_empty() {
                    return Ok(vec![format!("using @{handle}")]);
                }
                let turn =
                    wrap_inbound(channel, chat_id, user_id, message_id, &payload, attachments);
                return self.submit_to_current(&chat, message_id, turn).await;
            }
            if let Some(template) = self.template_by_handle(&chat, &handle) {
                let session_id = self.start_template_session(chat.clone(), template).await?;
                self.focus_session(&chat, session_id);
                if payload.is_empty() && attachments.is_empty() {
                    return Ok(vec![format!("using @{handle}")]);
                }
                let turn =
                    wrap_inbound(channel, chat_id, user_id, message_id, &payload, attachments);
                return self.submit_to_current(&chat, message_id, turn).await;
            }
        }
        let templates = self.templates_for_chat(&chat);
        if templates.len() > 1 {
            let mut handles: Vec<String> = templates.iter().map(|t| t.handle.clone()).collect();
            handles.sort();
            handles.dedup();
            return Ok(vec![format_ambiguous_dm_reply(&handles)]);
        }
        // A new thread's first message carries out the preset its channel
        // holds (`/new …` / `/use <sid>` typed at the channel level), so the
        // session's thread opens with this message rather than a command.
        let mut preset_replies = Vec::new();
        if chat.thread.is_some() && !self.current_session.contains(&chat) {
            if let Some(preset) = self.next_session_presets.remove(&chat.focus_key()) {
                if let Some(receipt) = self.handle_command(&chat, &preset).await? {
                    preset_replies =
                        self.reply_with_next_step(&chat, receipt, Some(NextStep::Session));
                }
            }
        }
        self.ensure_current_session(&chat).await?;
        let turn = wrap_inbound(channel, chat_id, user_id, message_id, text, attachments);
        let mut replies = preset_replies;
        replies.extend(self.submit_to_current(&chat, message_id, turn).await?);
        if chat.channel != "web"
            && !self.channel_supports_buttons(&chat.channel)
            && text.split_whitespace().next() == Some("/model")
        {
            if let Some(last) = replies.last_mut() {
                append_next_hint(last, NEXT_HINT_STATUS);
            }
        }
        Ok(replies)
    }

    /// v0.8.x (concurrency review §4.1 P1) — cheap, synchronous, read-only hot
    /// path hint for `spawn_inbound_consumer`: true when this inbound message
    /// MIGHT make [`Self::handle_message`] take a branch that spawns a
    /// brand-new session thread (`ensure_current_session`'s implicit
    /// first-message spawn — the common "new chat says hello" / "chat has no
    /// session yet" case). Deliberately conservative in BOTH directions
    /// because either wrong answer is safe, never a correctness bug: a
    /// `false` that turns out to need a spawn just runs the ordinary inline
    /// `handle_message` unchanged (today's behavior, holding the gateway lock
    /// across the spawn); a `true` that turns out NOT to need one just falls
    /// through inside [`Self::handle_message_shared`] to the same
    /// `handle_message` call. So this never has to track `handle_message`'s
    /// full branch tree exactly — it only needs to be right often enough to
    /// unblock the common case (see the daemon's `spawn_inbound_consumer` for
    /// how the two outcomes are used).
    ///
    /// A selection click, a recognized gateway command (`/new` `/role` `/use`
    /// `/clear` …), and an `@mention` are all left on the slow/legacy inline
    /// path in this pass — they have their OWN (rarer) spawning branches
    /// (`/new`, `/use` cold-resume, `/clear` legacy harness-recycle, an
    /// `@mention`-to-a-template) that still hold the gateway lock across
    /// their spawn, same as before this change (a documented, scoped
    /// limitation — see the locking-protocol comment on
    /// `spawn_inbound_consumer`).
    pub fn inbound_may_spawn(
        &self,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        thread: Option<&str>,
        text: &str,
        has_selection: bool,
    ) -> bool {
        if has_selection {
            return false;
        }
        if self.has_current_session(channel, chat_id, user_id, thread) {
            return false;
        }
        if Self::is_gateway_command(text) {
            return false;
        }
        if crate::router::parse_first_mention(text).is_some() {
            return false;
        }
        true
    }

    /// v0.8.x (concurrency review §4.1 P1) — production entry point for the
    /// daemon's inbound hot path (`spawn_inbound_consumer`) for a message
    /// [`Self::inbound_may_spawn`] flagged as a candidate for the implicit
    /// first-message spawn. LOCKING PROTOCOL: everything that reads/mutates
    /// gateway state runs under a freshly (re-)acquired `gateway.lock().await`
    /// guard held only across synchronous work; the slow
    /// `adapter.start_thread` await (tmux/subprocess spawn, stream-json
    /// `system:init`) runs with NO gateway lock held at all — the same shape
    /// [`Self::reconcile_restored_sessions_shared`] already established. Two
    /// concurrent inbound messages for the SAME chat that both observe "no
    /// session yet" are serialized through `SpawnClaims` (a lock separate
    /// from the gateway's own — the `PendingInteractions` house pattern) so
    /// only ONE of them actually spawns; the other waits for the claim to
    /// clear and then re-checks, finding the session the first one created.
    // Same inbound per-field shape as `handle_message` plus the `Arc<Mutex<Gateway>>`
    // handle this "shared" variant needs to manage the lock itself — allow the
    // arg count for the same reason `handle_message` does.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_message_shared(
        gateway: Arc<tokio::sync::Mutex<Gateway>>,
        channel: &str,
        chat_id: &str,
        user_id: &str,
        thread: Option<&str>,
        message_id: &str,
        text: &str,
        attachments: &[ChannelAttachment],
        selection: Option<&ChoiceReply>,
    ) -> Result<Vec<String>> {
        let chat = ChatKey::new(channel, chat_id, user_id).with_thread(thread);
        // A button standing for a shared-entry command runs exactly as if it
        // had been typed — through this entry, not the inline one.
        if let Some(command) = selection
            .and_then(|reply| reply.data.strip_prefix("act:"))
            .and_then(button_action_command)
            .filter(|command| Self::inbound_needs_shared_entry(command))
        {
            return Box::pin(Self::handle_message_shared(
                gateway,
                channel,
                chat_id,
                user_id,
                thread,
                message_id,
                &command,
                &[],
                None,
            ))
            .await;
        }
        // `/stop` before anything else: it is the one gateway command that has
        // to take a per-child claim, which means it cannot run inside a
        // `&mut Gateway` (issue #197 E). Handled here, where the lock can be
        // dropped between resolving the target and stopping it.
        if let Some(result) = Self::handle_stop_command_shared(&gateway, &chat, text).await {
            return result;
        }
        // `/delete` follows the same off-lock shape: it fences the session,
        // closes its process and removes the record in steps.
        if let Some(result) = Self::handle_delete_command_shared(&gateway, &chat, text).await {
            return result;
        }
        // Re-derive the "implicit spawn candidate" decision authoritatively
        // (the daemon's `inbound_may_spawn` call is only a hint to decide
        // inline-vs-background — this is the one that actually acts). Any
        // other shape (selection / command / mention / already-has-a-session)
        // falls straight through to the ordinary `handle_message` call below,
        // unchanged.
        let candidate_shape = selection.is_none()
            && !Self::is_gateway_command(text)
            && crate::router::parse_first_mention(text).is_none();
        let candidate = if candidate_shape {
            let g = crate::latency::gateway_lock(&gateway, "im.turn.candidate").await;
            // A preset session is started inline by `handle_message`.
            !g.has_current_session(channel, chat_id, user_id, thread)
                && !g.next_session_presets.contains_key(&chat.focus_key())
        } else {
            false
        };
        if candidate {
            let claims = Arc::clone(
                &crate::latency::gateway_lock(&gateway, "im.turn.spawn_claims")
                    .await
                    .spawn_claims,
            );
            // Hold the per-chat claim across plan+spawn+apply so a second
            // concurrent "no session yet" message for this SAME chat (thread)
            // waits here instead of racing to spawn a duplicate session.
            let _claim = claims.lock_for(&chat).await;
            let outcome = {
                let mut g = crate::latency::gateway_lock(&gateway, "im.turn.spawn_plan").await;
                g.plan_ensure_current_session(&chat)?
            };
            if let EnsureSessionOutcome::Spawn(plan) = outcome {
                // The slow part — deliberately NO gateway lock held here.
                let thread = match Self::spawn_for_new_session_plan(&plan).await {
                    Ok(thread) => thread,
                    Err(err) => {
                        crate::latency::gateway_lock(&gateway, "im.turn.spawn_rollback")
                            .await
                            .forget_principal(&plan.id);
                        return Err(err.into());
                    }
                };
                let sid = {
                    let mut g = crate::latency::gateway_lock(&gateway, "im.turn.spawn_apply").await;
                    let outcome = g
                        .apply_new_session(*plan, thread, None, false, None)
                        .await?;
                    let sid = outcome.id.clone();
                    g.announce_thread_session(&chat, &sid);
                    g.drain_and_dispatch_pending_turns(&sid).await;
                    sid
                };
                let _ = sid;
            }
            // `_claim` (and thus the per-chat single-flight) releases here,
            // waking any waiter for this same chat.
        }
        crate::latency::gateway_lock(&gateway, "im.turn.handle")
            .await
            .handle_message(
                channel,
                chat_id,
                user_id,
                thread,
                message_id,
                text,
                attachments,
                selection,
            )
            .await
    }

    /// Resolve and AUTHORIZE a `/stop <sid>` without stopping anything.
    ///
    /// v0.8.18 柱2 档0 — own-only: a chat can `/stop` only its own session.
    /// Not-resident is not not-there: a detached body (alive from before a
    /// restart) and a RELEASED session (patele holds no process, but the next
    /// message would resume it) are both stoppable through the same gate,
    /// resolved from their `meta.json` owner — otherwise "stop the thing I'm
    /// talking to" would fail on exactly the sessions whose process was let go.
    fn plan_stop_command(&self, chat: &ChatKey, sid: &str) -> StopCommandPlan {
        match self.authorize_sid_command(chat, sid) {
            Ok(sid) => {
                let was_detached = self.is_session_detached(&sid);
                StopCommandPlan::Stop { sid, was_detached }
            }
            Err(error) => StopCommandPlan::Refuse(error.to_string()),
        }
    }

    /// Resolve and AUTHORIZE a sid-addressed destructive command (`/stop`,
    /// `/delete`): own-only — a chat can address only its own session (or the
    /// shared web-pool session). Not-resident is not not-there: a detached body
    /// (alive from before a restart) and a RELEASED session are both
    /// addressable through the same gate, resolved from their `meta.json`
    /// owner.
    fn authorize_sid_command(&self, chat: &ChatKey, sid: &str) -> Result<String> {
        let accessible = self
            .sessions
            .get(sid)
            .map(|s| self.chat_can_access(chat, s))
            .unwrap_or_else(|| self.chat_can_access_sid(chat, sid));
        if !accessible {
            anyhow::bail!("unknown session for this chat: {sid}");
        }
        Ok(sid.to_string())
    }

    /// The IM `/stop` leg of [`Self::handle_message_shared`]: plan under a short
    /// lock, drop it, stop through the one door that takes the child's claim.
    /// `None` = this message is not a `/stop` and belongs to the ordinary path.
    async fn handle_stop_command_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        chat: &ChatKey,
        text: &str,
    ) -> Option<Result<Vec<String>>> {
        let mut parts = text.split_whitespace();
        if parts.next() != Some("/stop") {
            return None;
        }
        let Some(sid) = parts.next() else {
            return Some(Err(anyhow!(
                "/stop 必须带 session id:/stop <sid>(安全起见不支持裸 /stop)"
            )));
        };
        let plan = crate::latency::gateway_lock(gateway, "im.stop.plan")
            .await
            .plan_stop_command(chat, sid);
        let (sid, was_detached) = match plan {
            StopCommandPlan::Refuse(reason) => return Some(Ok(vec![reason])),
            StopCommandPlan::Stop { sid, was_detached } => (sid, was_detached),
        };
        // No gateway lock held: the door below takes the child's delegation
        // claim first, exactly as `agent_stop` does.
        Some(match Self::stop_session_shared(gateway, &sid).await {
            Err(error) => Err(error),
            Ok(outcome) => {
                let reply = stop_command_receipt(&sid, was_detached, &outcome);
                // The same next step every other IM command gets: this leg
                // answers ahead of `handle_command`, so it adds its own.
                let g = crate::latency::gateway_lock(gateway, "im.stop.next_step").await;
                Ok(g.reply_with_next_step(chat, reply, command_next_step("/stop")))
            }
        })
    }

    /// The IM `/delete` leg of [`Self::handle_message_shared`]. Deletion is
    /// destructive and must fence the session out of the live map, close its
    /// process, then remove the record — [`Self::delete_session_shared`] does
    /// that three-phase plan → close → forget with the lock dropped between
    /// steps, so it cannot run under `&mut Gateway`. Handled here, like
    /// `/stop`, where the lock can be dropped.
    async fn handle_delete_command_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        chat: &ChatKey,
        text: &str,
    ) -> Option<Result<Vec<String>>> {
        let mut parts = text.split_whitespace();
        if parts.next() != Some("/delete") {
            return None;
        }
        let Some(sid) = parts.next() else {
            return Some(Err(anyhow!(
                "/delete 必须带 session id:/delete <sid>(销毁不可逆,不支持裸 /delete)"
            )));
        };
        // Authorize under a short lock, drop it, then delete through the
        // shared door (which fences + closes the process + removes the record).
        let authorized = crate::latency::gateway_lock(gateway, "im.delete.plan")
            .await
            .authorize_sid_command(chat, sid);
        let sid = match authorized {
            Ok(sid) => sid,
            // Refusal is an ordinary reply (like `/stop`'s), not an error.
            Err(error) => return Some(Ok(vec![error.to_string()])),
        };
        Some(match Self::delete_session_shared(gateway, &sid).await {
            Err(error) => Err(error),
            Ok(()) => {
                let reply =
                    format!("deleted session {sid} — records, context and list entry are gone");
                let g = crate::latency::gateway_lock(gateway, "im.delete.next_step").await;
                Ok(g.reply_with_next_step(chat, reply, command_next_step("/delete")))
            }
        })
    }

    async fn handle_command(&mut self, chat: &ChatKey, text: &str) -> Result<Option<String>> {
        let trimmed = text.trim();
        if !trimmed.starts_with('/') {
            return Ok(None);
        }
        let mut parts = trimmed.split_whitespace();
        let cmd = parts.next().unwrap_or_default();
        // Shorter aliases for the fleet/navigation verbs funnel into the same
        // arms as their canonical spellings. Both spellings stay registered in
        // `GATEWAY_COMMANDS` (so `is_gateway_command` recognizes each), and
        // this normalization is what makes `/project` == `/projects` and
        // `/list` == `/sessions` at dispatch time.
        let cmd = match cmd {
            "/project" => "/projects",
            "/list" => "/sessions",
            other => other,
        };
        match cmd {
            "/inbox" => Ok(Some(self.handle_inbox_command(chat, trimmed)?)),
            "/new" => {
                let args: Vec<&str> = parts.collect();
                let NewSessionArgs {
                    vendor,
                    role,
                    permission_mode,
                    protocol,
                    tuning,
                } = parse_new_command_args(&args)?;
                let project = self.require_current_project(chat)?;
                let handle = role.clone();
                let outcome = self
                    .start_session(
                        chat.clone(),
                        project,
                        vendor,
                        role,
                        handle,
                        permission_mode,
                        protocol,
                        tuning,
                    )
                    .await?;
                Ok(Some(Self::new_session_receipt(&outcome)))
            }
            "/role" => {
                let role = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("用法: /role <role>"))?
                    .to_string();
                let sid = self.switch_current_role(chat, role.clone()).await?;
                Ok(Some(format!("switched session {sid} to role {role}")))
            }
            "/rename" => {
                // Raw remainder (like `/newproject`'s path arg) — a title may
                // contain spaces, so this must NOT be whitespace-split.
                let mut it = trimmed.splitn(2, char::is_whitespace);
                let _cmd = it.next();
                let rest = it.next().unwrap_or("").trim();
                if rest.is_empty() {
                    return Err(anyhow!(
                        "用法: /rename [<sid>] <新标题>(省略 sid = 重命名当前会话)"
                    ));
                }
                // `[<sid>] <title>` — same leading-id convention as
                // /stop /use /interrupt. Splitting only when a REMAINDER
                // follows keeps `/rename s3` meaning "title the current
                // session s3", not "rename s3 to nothing".
                let (sid, raw_title) = match split_leading_sid(rest) {
                    Some((sid, title)) => (sid.to_string(), title),
                    None => {
                        let sid = self.current_session.get(chat).ok_or_else(|| {
                            anyhow!(
                                "/rename 需要一个活动会话:先 /new 或发条消息,\
                                 也可以 /rename <sid> <新标题> 指名重命名。"
                            )
                        })?;
                        (sid, rest)
                    }
                };
                // Own-only, live or stopped (a history session is renameable
                // too) — same visibility rule every other sid-addressed
                // command applies.
                if !self.chat_can_access_sid(chat, &sid) {
                    return Ok(Some(format!("unknown session for this chat: {sid}")));
                }
                let renamed = self.rename_session(&sid, raw_title).await?;
                Ok(Some(render_rename_receipt(&renamed)))
            }
            "/use" => {
                let arg = parts
                    .next()
                    .ok_or_else(|| anyhow!("/use requires a session id or @role"))?;
                // v0.8.23 review §3.2-5 — `/use @<role>` shorthand: resolve to
                // the chat-visible session with that role, most recently
                // active wins (silent recency tie-break). Only matches LIVE
                // sessions (a cold-resume-by-role would be ambiguous with a
                // stopped session's history); an unmatched role lists what IS
                // available.
                let owned_id;
                let id: &str = if let Some(role) = arg.strip_prefix('@') {
                    owned_id = self.resolve_use_role_shorthand(chat, role)?;
                    &owned_id
                } else {
                    arg
                };
                // The switch itself lives in `use_session` (shared with the
                // clickable session picker's `nav:use:<sid>` button tap).
                self.use_session(chat, id).await.map(Some)
            }
            "/stop" => {
                // The COMMAND is resolved here; the stop itself is not. Settling
                // a stopped session's delegation requests needs that child's
                // single-flight claim, and a claim is always taken BEFORE the
                // gateway lock — which `&mut self` is already holding, so this
                // door cannot take one without inverting the order (issue #197
                // E). [`Gateway::handle_message_shared`] runs the plan under a
                // short lock, drops it, and stops through the one door that can.
                let sid = parts.next().ok_or_else(|| {
                    anyhow!("/stop 必须带 session id:/stop <sid>(安全起见不支持裸 /stop)")
                })?;
                Ok(Some(match self.plan_stop_command(chat, sid) {
                    StopCommandPlan::Refuse(reason) => reason,
                    StopCommandPlan::Stop { sid, .. } => format!(
                        "/stop {sid} must be routed through the shared entry point \
                         (it takes the session's delegation claim before the gateway lock)"
                    ),
                }))
            }

            "/delete" => {
                // Same off-lock shape as `/stop`: deletion fences the session
                // and closes its process, so it is handled in
                // [`Gateway::handle_message_shared`]. This arm only answers the
                // inline (mis-routed) case instead of silently swallowing it.
                let sid = parts.next().ok_or_else(|| {
                    anyhow!("/delete 必须带 session id:/delete <sid>(销毁不可逆,不支持裸 /delete)")
                })?;
                Ok(Some(format!(
                    "/delete {sid} must be routed through the shared entry point \
                     (it fences the session and closes its process off the gateway lock)"
                )))
            }

            "/history" => {
                // Read-only transcript peek — live, released, or stopped alike
                // (anything with an on-disk `meta.json` + `turns.jsonl`).
                // Bare = the current session. Never spawns or mutates: the
                // answer comes straight from `turns.jsonl`.
                let sid = match parts.next() {
                    Some(id) => id.to_string(),
                    None => self.current_session.get(chat).ok_or_else(|| {
                        anyhow!("/history 需要一个会话:先 /use <sid> 或 /new,或 /history <sid> 指名查看")
                    })?,
                };
                if !self.chat_can_access_sid(chat, &sid) {
                    return Ok(Some(format!("unknown session for this chat: {sid}")));
                }
                let (slug, project_dir, meta) = self.find_meta_for_sid(&sid)?;
                Ok(Some(render_history(&sid, &slug, &meta, &project_dir)))
            }

            "/interrupt" => {
                // Interrupt the session's CURRENTLY-RUNNING turn WITHOUT
                // destroying it — the context survives, so the user can then
                // `/model` switch / send a follow-up on the same session. This
                // is the missing middle between a plain turn and `/stop`
                // (destroy). It is a GATEWAY command (handled here, before
                // `submit_to_current`), so it reaches the adapter OUT-OF-BAND
                // via `interrupt_turn` (stream-json `interrupt` control_request
                // / TUI ESC / legacy harness `turn/interrupt`) and never queues behind
                // the running turn. Unlike `/stop` (explicit sid for safety), a
                // bare `/interrupt` targets the CURRENT session — non-destructive,
                // so fat-fingering it just stops the live turn.
                let sid = match parts.next() {
                    Some(id) => id.to_string(),
                    None => self.current_session.get(chat).ok_or_else(|| {
                        anyhow!("/interrupt 需要一个活动会话(或 /interrupt <sid>)")
                    })?,
                };
                // Own-only ACL — identical to /stop (a chat can interrupt only
                // its own / the shared web-pool session).
                let detached = self.is_session_detached(&sid);
                let accessible = match self.sessions.get(&sid) {
                    Some(s) => self.chat_can_access(chat, s),
                    None => detached && self.chat_can_access_sid(chat, &sid),
                };
                if !accessible {
                    return Ok(Some(format!("unknown session for this chat: {sid}")));
                }
                self.interrupt_session(&sid).await?;
                if detached {
                    return Ok(Some(format!(
                        "正在结束 {sid} 重启前遗留的进程(它启动的后台进程继续运行,结束后会列出);{sid} 随后按原上下文恢复,排队的消息接着送达"
                    )));
                }
                Ok(Some(format!(
                    "已中断 session {sid} 当前 turn(会话保留,可继续 /model 等)"
                )))
            }
            "/cd" => {
                let project = parts
                    .next()
                    .ok_or_else(|| anyhow!("/cd requires a project"))?;
                // The switch itself lives in `change_project` (shared with the
                // clickable project picker's `nav:cd:<slug>` button tap).
                self.change_project(chat, project).map(Some)
            }
            "/newproject" => {
                // `/newproject <slug> <path>` — the path is the remainder
                // of the line so it may contain spaces. Splitting on the
                // first two whitespace runs keeps the path intact.
                let mut it = trimmed.splitn(3, char::is_whitespace);
                let _cmd = it.next();
                let slug = it
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("用法: /newproject <slug> <项目路径>"))?;
                let path = it
                    .next()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| anyhow!("用法: /newproject <slug> <项目路径>"))?;
                // v0.8.20 convergence — own the project by the CANONICAL identity
                // (`user:<tenant>` for a tenant bot), so the tenant's web console
                // sees the IM-bot-created project too (web ACL is project-owned).
                let owner_id = canonical_owner(chat).identity();
                // Creating a project in a chat means "I want to work here now":
                // `create_project` switches the chat into the new project (like a
                // `/cd`), so the next message spawns a session there instead of
                // landing back in the previous project.
                self.create_project(chat, slug, path, Some(&owner_id))
                    .map(Some)
            }
            "/sessions" => {
                // Default = the current project only (so switching between
                // projects never shows a confusing cross-project pile). `all`
                // (or `*`) opts into the full fleet across every project.
                let all = parts
                    .next()
                    .is_some_and(|a| a.eq_ignore_ascii_case("all") || a == "*");
                let text = self.render_sessions(chat, all).await;
                // On a button-capable channel (Telegram) the SAME list is
                // delivered via the event sink as text + one inline "switch"
                // button per live session (`nav:use:<sid>` tap → `/use`); the
                // command then returns no inline reply. Every other channel
                // (web's structured session frame, chat's text-only send, the
                // test mock) keeps the plain-text reply unchanged.
                if self.channel_supports_buttons(&chat.channel) {
                    let options = self.session_switch_options(chat, all);
                    self.emit_list_options(chat, text, options);
                    Ok(None)
                } else {
                    Ok(Some(text))
                }
            }
            "/status" => Ok(Some(self.render_status(chat).await)),
            "/mcp" => self.rebuild_tool_surface(chat).await.map(Some),
            "/projects" => {
                // Button-capable channel (Telegram) → a text header + one inline
                // "switch" button per project (`nav:cd:<slug>` tap → `/cd`),
                // delivered via the event sink. Others keep the bare
                // newline-separated slug list as an inline reply.
                if self.channel_supports_buttons(&chat.channel) {
                    let options = self.project_switch_options(chat);
                    let cur = self.current_project_label(chat);
                    self.emit_list_options(
                        chat,
                        format!("📁 项目(点击切换,✓ = 当前 {cur}):"),
                        options,
                    );
                    Ok(None)
                } else {
                    Ok(Some(self.render_projects(chat)))
                }
            }
            "/help" => Ok(Some(format!(
                "📁 当前项目: {}\n\n{}",
                self.current_project_label(chat),
                render_help()
            ))),
            _ => Ok(None),
        }
    }

    fn handle_inbox_command(&mut self, chat: &ChatKey, trimmed: &str) -> Result<String> {
        self.gc_failed_scheduled(chrono::Utc::now());
        let rest = trimmed.strip_prefix("/inbox").unwrap_or("").trim();
        if rest.is_empty() {
            let mut items = self
                .scheduled_items
                .values()
                .filter(|entry| self.chat_can_access_scheduled_entry(chat, entry))
                .map(|entry| entry.item.clone())
                .collect::<Vec<_>>();
            items.sort_by(crate::scheduled::scheduled_order);
            if items.is_empty() {
                return Ok(format!(
                    "📥 /inbox is empty (daemon timezone: {})",
                    crate::scheduled::daemon_timezone_label()
                ));
            }
            let mut lines = vec![format!(
                "📥 scheduled messages (daemon timezone: {})",
                crate::scheduled::daemon_timezone_label()
            )];
            for item in items {
                let when = item
                    .send_at
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M");
                let state = match item.status {
                    crate::scheduled::ScheduledStatus::Pending => String::new(),
                    crate::scheduled::ScheduledStatus::Failed => format!(
                        " [failed: {}]",
                        item.fail_reason.as_deref().unwrap_or("unknown error")
                    ),
                };
                lines.push(format!(
                    "{} · {} · {} · {}{}",
                    item.id,
                    item.sid,
                    when,
                    crate::scheduled::preview(&item.text),
                    state
                ));
            }
            return Ok(lines.join("\n"));
        }

        if rest == "cancel" || rest.starts_with("cancel ") {
            let mut parts = rest["cancel".len()..].split_whitespace();
            let id = parts
                .next()
                .ok_or_else(|| anyhow!("usage: /inbox cancel <dN>"))?;
            if parts.next().is_some() {
                return Err(anyhow!("usage: /inbox cancel <dN>"));
            }
            let entry = self
                .scheduled_items
                .get(id)
                .cloned()
                .filter(|entry| self.chat_can_access_scheduled_entry(chat, entry))
                .ok_or_else(|| anyhow!("unknown scheduled message for this chat: {id}"))?;
            self.cancel_scheduled_message(&entry.item.sid, id)?;
            return Ok(format!("cancelled {id}"));
        }

        let (when, text) = parse_inbox_create_args(rest)?;
        let send_at = crate::scheduled::parse_send_time(&when)?;
        let sid = self.current_session.get(chat).ok_or_else(|| {
            anyhow!("/inbox needs a current session; use /sessions then /use <sid>")
        })?;
        let visible_pending = self
            .scheduled_items
            .values()
            .filter(|entry| {
                entry.item.status == crate::scheduled::ScheduledStatus::Pending
                    && self.chat_can_access_scheduled_entry(chat, entry)
            })
            .count();
        let item = self.create_scheduled_message_inner(
            &sid,
            text,
            send_at,
            canonical_owner(chat).identity(),
            Some(chat.channel.clone()),
            Some(chat.chat_id.clone()),
            visible_pending,
        )?;
        Ok(format!(
            "scheduled {} → {} at {} ({})",
            item.id,
            item.sid,
            item.send_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M"),
            crate::scheduled::daemon_timezone_label()
        ))
    }

    fn chat_can_access_scheduled_entry(&self, chat: &ChatKey, entry: &ScheduledEntry) -> bool {
        if let Some(session) = self.sessions.get(&entry.item.sid) {
            return self.chat_can_access(chat, session);
        }
        self.session_catalog
            .find_or_load(&entry.item.sid, &self.projects)
            .map(|entry| {
                self.project_session_owner_visible(chat, &entry.meta.slug, &entry.meta.owner)
            })
            .unwrap_or(false)
    }

    /// Switch the chat's current project to `project` — the `/cd` core, shared
    /// with the clickable project picker (`nav:cd:<slug>` button tap).
    ///
    /// Picks up a project registered in `config.yaml` after the daemon started
    /// (the in-memory map is a cache; config.yaml is the source of truth), then
    /// moves the active session to follow the switch: adopt an existing session
    /// this chat owns in the target project (deterministic smallest id), else
    /// clear the active session so the next message spawns one there.
    fn change_project(&mut self, chat: &ChatKey, project: &str) -> Result<String> {
        self.ensure_project_loaded(project);
        // Existence AND ownership in one gate (same policy as the picker /
        // `/projects` / web REST): a chat may `/cd` only into a project it can
        // SEE, so a tenant can't switch into — and then spawn sessions in — the
        // admin's project by typing its slug. A hidden or nonexistent slug reads
        // identically ("unknown project"), disclosing nothing.
        if !self.can_see_project(chat, project) {
            return Err(anyhow!("unknown project: {project}"));
        }
        self.current_project.set(chat, project);
        let adopted = self.adopt_session_in_project(chat, project);
        self.persist_routing()?;
        Ok(match adopted {
            Some(sid) => format!("project set to {project} (switched to {sid})"),
            None => format!("project set to {project} (next message starts a session there)"),
        })
    }

    /// Switch the chat's focus to session `id` — the `/use <sid>` core, shared
    /// with the clickable session picker (`nav:use:<sid>` button tap).
    ///
    /// ACL is own-only (`chat_can_access` / `owner_identity_visible`): a chat
    /// reaches only the sessions it owns plus the shared web pool. A session
    /// that isn't live is cold-resumed from its `meta.json` after the same
    /// owner check, so a button on a since-stopped session still works.
    async fn use_session(&mut self, chat: &ChatKey, id: &str) -> Result<String> {
        // v0.8.18 柱2 档0 — own-only: a chat can `/use` only its own (or a
        // shared web-pool) session; another chat's reads as unknown. Same-user
        // web↔IM reach returns via 档1; replies follow the per-turn submitter.
        let live_session = self
            .sessions
            .get(id)
            .filter(|s| self.chat_can_access(chat, s));
        if live_session.is_none() {
            // v0.8.21 — try to cold-resume a stopped session from meta.json.
            // ACL pre-check: peek at the stored owner BEFORE spawning so we
            // don't leak session existence to an unauthorised chat.
            let acl_ok = self
                .find_meta_for_sid(id)
                .ok()
                .map(|(slug, _, meta)| self.project_session_owner_visible(chat, &slug, &meta.owner))
                .unwrap_or(false);
            if !acl_ok {
                return Ok(format!("unknown session for this chat: {id}"));
            }
            // The caller's canonical identity, placed in the thread that asked
            // (focus is per thread; the identity is the conversation's).
            let caller = ChatKey::from_identity(&canonical_owner(chat).identity())
                .unwrap_or_else(web_api_chat)
                .with_thread(chat.thread.as_deref());
            // IM already owner-checked above, so no project-slug binding is
            // needed here — pass None.
            match self.resume_stopped_session_as(id, caller, None).await {
                Ok(resumed_sid) => {
                    // Move current project to this session's project, and bind
                    // the reply target to THIS chat key.
                    // `resume_stopped_session` can only route by the caller's
                    // canonical IDENTITY (`ChatKey::from_identity` forces
                    // `user_id = chat_id`); the FOCUS tables no longer care
                    // (they key by the chat — see `ChatKey::focus_key`), but
                    // `reply_to` is a concrete delivery route, so it is still
                    // repointed at the chat that actually spoke.
                    if let Some(s) = self.sessions.get(&resumed_sid) {
                        let proj = s.project.clone();
                        if let Ok(mut target) = s.reply_to.lock() {
                            *target = chat.clone();
                        }
                        self.current_project.set(chat, proj);
                    }
                    self.focus_session(chat, resumed_sid.clone());
                    self.persist_routing()?;
                    return Ok(format!("resumed session {resumed_sid}"));
                }
                // The ACL was already checked above (acl_ok), so a failure here
                // is NOT "not yours" — it is the resume itself (almost always a
                // spawn failure). Surface the real cause instead of swallowing
                // it as "unknown session", which hid `spawn pi: …` behind a
                // misleading ACL read.
                Err(err) => return Ok(format!("resume session {id} failed: {err:#}")),
            }
        }
        let session = live_session.expect("checked above");
        let sid = session.id.clone();
        let project = session.project.clone();
        if let Ok(mut target) = session.reply_to.lock() {
            *target = chat.clone();
        }
        // Switching INTO a session moves the chat's "current project" to that
        // session's project, so a following /new (and /cd's default) lands in
        // the same project you just switched into — not the stale prior one.
        self.current_project.set(chat, project);
        self.focus_session(chat, sid.clone());
        self.persist_routing()?;
        Ok(format!("using session {sid}"))
    }

    /// Resolve a `nav:` switch-button tap (`cd:<slug>` / `use:<sid>`) by
    /// delegating to the SAME switch logic `/cd` / `/use` use (ACL + cold
    /// resume included). The payload is self-describing, so no pending-registry
    /// entry is consulted; a stale button just re-runs the (idempotent) switch
    /// or reads as an unknown target.
    async fn resolve_nav_selection(&mut self, chat: &ChatKey, nav: &str) -> Result<Vec<String>> {
        if let Some(slug) = nav.strip_prefix("cd:") {
            let reply = self.change_project(chat, slug)?;
            return Ok(self.reply_with_next_step(chat, reply, Some(NextStep::Sessions)));
        }
        if let Some(sid) = nav.strip_prefix("use:") {
            if let Some(reply) = self.preset_next_session(chat, &format!("/use {sid}"))? {
                return Ok(self.reply_with_next_step(chat, reply, Some(NextStep::Preset)));
            }
            let reply = self.use_session(chat, sid).await?;
            return Ok(self.reply_with_next_step(chat, reply, Some(NextStep::Session)));
        }
        Ok(vec!["invalid selection".to_string()])
    }

    /// Record whether the live channel `name` (`"telegram"`, `"chat"`,
    /// `"telegram@<tenant>"` …) renders option buttons — the provider's own
    /// [`crate::transport::Channel::native_buttons`], reported by the daemon
    /// whenever it (re)builds a channel. The gateway never names a platform.
    pub fn bind_channel_buttons(&mut self, name: &str, native: bool) {
        if native {
            self.button_channels.insert(name.to_string());
        } else {
            self.button_channels.remove(name);
        }
    }

    /// Record whether the live channel `name` gives every session its own
    /// thread — the provider's [`crate::transport::Channel::session_threads`],
    /// reported by the daemon like [`Self::bind_channel_buttons`].
    pub fn bind_channel_threads(&mut self, name: &str, threads: bool) {
        if threads {
            self.thread_channels.insert(name.to_string());
        } else {
            self.thread_channels.remove(name);
        }
    }

    /// A chat at the CHANNEL level of a channel that threads sessions — where
    /// a session never lives, so commands there preset the next one.
    fn at_threaded_channel_level(&self, chat: &ChatKey) -> bool {
        chat.thread.is_none() && self.thread_channels.contains(&chat.channel)
    }

    /// Whether a chat's channel renders message `options` as tappable
    /// buttons ([`Self::bind_channel_buttons`]). A picker there is text +
    /// buttons; everywhere else (web's structured session frame, a channel
    /// whose clicks are not wired) it stays a plain-text reply.
    fn channel_supports_buttons(&self, channel: &str) -> bool {
        self.button_channels.contains(channel)
    }

    /// Project slugs `chat` may SEE — backs `/projects`, the `/cd` picker, and
    /// the `/status` project count. Same source web and `patele status` use
    /// (`collect_projects`: config.yaml filtered to on-disk `state.json`),
    /// filtered through the SAME ownership policy the web REST project list
    /// applies (`build_projects` → `Identity::can_see_owner`): a tenant sees only
    /// its own `user:<id>` projects, the operator/admin sees every non-tenant
    /// project. This is the IM twin of `build_projects`, so IM and web never
    /// diverge on who sees which project (the multi-user isolation contract).
    ///
    /// The candidate set is the UNION of the on-disk catalog and the in-memory
    /// routing registry, so this agrees with [`Self::can_see_project`] (which
    /// authorizes off `self.projects`) by construction — the list and the door
    /// used to disagree, and now that the list also drives project RESOLUTION
    /// (`current_project_for`), a project you may `/cd` into but that the
    /// catalog hasn't materialized would have read as "you have no project".
    /// Ownership comes from the persisted `ProjectState.owner`; with no
    /// `project_paths` wired (unit tests) every project reads as unowned, i.e.
    /// operator-visible and tenant-hidden — the same fail-safe as the web ACL.
    fn visible_project_slugs(&self, chat: &ChatKey) -> Vec<String> {
        let mut slugs: BTreeSet<String> = self.projects.keys().cloned().collect();
        if let Some(paths) = &self.project_paths {
            if let Ok(summaries) = patele_core::collect_projects(paths) {
                slugs.extend(summaries.into_iter().map(|s| s.state.slug));
            }
        }
        slugs
            .into_iter()
            .filter(|slug| {
                self.chat_can_see_project_owner(chat, self.project_owner(slug).as_deref())
            })
            .collect()
    }

    /// Whether `chat` may see/address the project `slug` — existence AND
    /// ownership, the gate behind `/cd <slug>`. Existence via the in-memory
    /// registry (as before); ownership via the SAME core policy as the picker /
    /// web REST, so a tenant can't `/cd` into the admin's project by typing its
    /// slug (visibility alone isn't enough — addressing must be gated too).
    fn can_see_project(&self, chat: &ChatKey, slug: &str) -> bool {
        self.projects.contains_key(slug)
            && self.chat_can_see_project_owner(chat, self.project_owner(slug).as_deref())
    }

    /// The persisted `ProjectState.owner` of `slug` (`None` when unset or the
    /// state can't be read — treated as unowned: operator-visible, tenant-hidden,
    /// a fail-safe that matches the web ACL).
    fn project_owner(&self, slug: &str) -> Option<String> {
        self.project_paths
            .as_ref()
            .and_then(|paths| patele_core::ProjectState::load(&paths.project_state(slug)).ok())
            .and_then(|state| state.owner)
    }

    /// Canonical tenant principal inherited by every session in a tenant-owned
    /// project. Operator-owned projects deliberately return `None`: separate
    /// admin IM chats keep their own session identities.
    fn tenant_project_owner(&self, slug: &str) -> Option<ChatKey> {
        let owner = self.project_owner(slug)?;
        patele_core::identity::is_tenant_owned(Some(&owner))
            .then(|| ChatKey::from_identity(&owner))
            .flatten()
    }

    /// Concrete web delivery route for a tenant project's principal.
    fn tenant_project_owner_reply_target(&self, slug: &str) -> Option<ChatKey> {
        self.tenant_project_owner(slug)
            .map(|owner| reply_target_for_owner(&owner))
    }

    /// Re-attach `sid`'s own thread to a reply `target` that carries none.
    ///
    /// A turn nobody typed in this thread (a delegation completion
    /// notification, a drained internal turn, a web submit to an IM-owned
    /// session) answers to an OWNER-derived target, and an owner is a
    /// conversation, never a thread ([`canonical_owner`]). On a channel that
    /// threads sessions that answer would land top-level and read as "not this
    /// thread's focus" — dropping its IM leg — so the session's thread is put
    /// back: the one thread of that conversation bound to `sid` (a session
    /// lives in at most one, see [`FocusRoutes::set`]). Nothing bound (and
    /// every single-stream channel) → `target` unchanged. The ONE place this
    /// rule lives; every owner-derived reset goes through
    /// [`Self::owner_reply_target`] / [`Self::owner_reply_target_for_meta`].
    fn with_bound_thread(&self, target: ChatKey, sid: &str) -> ChatKey {
        if target.thread.is_some() {
            return target;
        }
        let bound = self
            .current_session
            .threads_bound_to(&target.channel, &target.chat_id, sid);
        match bound.last() {
            Some(thread) => target.with_thread(Some(thread)),
            None => target,
        }
    }

    /// Where a turn that did not come from a chat answers for a LIVE session:
    /// the tenant project's web console for a tenant-owned project, else the
    /// session owner's own frontend — with the session's thread re-attached
    /// ([`Self::with_bound_thread`]).
    fn owner_reply_target(&self, session: &GatewaySession) -> ChatKey {
        let target = match self.tenant_project_owner_reply_target(&session.project) {
            Some(target) => target,
            None => {
                // A session one of the owner's IM chats switched to (or last
                // drove) and still has in focus lives THERE now — its
                // follow-ups go to that chat, not back to the one that created
                // it. One target, never a broadcast: seeing a session from
                // several chats must not make it push to all of them.
                let current = pump_target(session);
                if current.channel != "web"
                    && self.current_session.is_focused(&current, &session.id)
                {
                    return current;
                }
                reply_target_for_owner(&session.owner)
            }
        };
        self.with_bound_thread(target, &session.id)
    }

    /// [`Self::owner_reply_target`] for a sid with no live record, resolved
    /// from its `meta.json` owner (the admin web console when that is unset).
    fn owner_reply_target_for_meta(&self, slug: &str, meta: &SessionMeta) -> ChatKey {
        let target = self
            .tenant_project_owner_reply_target(slug)
            .or_else(|| {
                ChatKey::from_identity(&meta.owner).map(|owner| reply_target_for_owner(&owner))
            })
            .unwrap_or_else(web_api_chat);
        self.with_bound_thread(target, &meta.sid)
    }

    /// One "switch project" button per project (`nav:cd:<slug>`), the current
    /// one marked `✓`. Payloads over Telegram's 64-byte `callback_data` cap are
    /// dropped (a pathologically long slug still shows in the text list).
    fn project_switch_options(&self, chat: &ChatKey) -> Vec<MessageOption> {
        let cur = self.current_project_for(chat).unwrap_or_default();
        let mut options: Vec<MessageOption> = self
            .visible_project_slugs(chat)
            .into_iter()
            .map(|slug| {
                // A consistent leading glyph (✓ current / ▸ others) lines the
                // labels up on the left, so the picker reads as a tidy list
                // rather than centre-floating text (owner req).
                let label = if slug == cur {
                    format!("✓ {slug}")
                } else {
                    format!("▸ {slug}")
                };
                MessageOption {
                    weight: Default::default(),
                    data: format!("nav:cd:{slug}"),
                    label,
                    id: slug,
                }
            })
            .filter(|o| o.data.len() <= TELEGRAM_CALLBACK_MAX)
            .collect();
        left_align_option_labels(&mut options);
        options
    }

    /// One "switch session" button per chat-visible session — RESIDENT and
    /// RELEASED alike (`nav:use:<sid>`), the current one marked `✓` and a
    /// released one `💤`. Scoped, ordered and bounded like
    /// [`Self::render_sessions`] (current project unless `all`; recency then
    /// numeric-sid descending) so the buttons track the text list row for row.
    /// `/use` cold-resumes a released sid, so the button is as real as any
    /// other; only an explicitly STOPPED session has no button.
    fn session_switch_options(&self, chat: &ChatKey, all: bool) -> Vec<MessageOption> {
        let cur = self.current_project_for(chat).unwrap_or_default();
        let mut memo = ProjectPrincipalMemo::new();
        let mut visible: Vec<&GatewaySession> = self
            .sessions
            .values()
            .filter(|s| self.chat_can_access_with(chat, s, &mut memo))
            .filter(|s| all || s.project == cur)
            .collect();
        visible.sort_by(|a, b| {
            let la = self.session_last_active(a);
            let lb = self.session_last_active(b);
            lb.cmp(&la)
                .then_with(|| session_index(&b.id).cmp(&session_index(&a.id)))
        });
        let released: Vec<(String, SessionMeta)> = self
            .released_session_metas(None)
            .into_iter()
            .filter(|(slug, meta)| {
                (all || slug == &cur)
                    && self.project_owner_visible_with(chat, slug, &meta.owner, &mut memo)
            })
            .collect();
        let current_sid = self.current_session.get(chat);
        let rows: Vec<SessionRowSource<'_>> = visible
            .iter()
            .map(|s| SessionRowSource::Resident(s))
            .chain(
                released
                    .iter()
                    .map(|(slug, meta)| SessionRowSource::Released(slug, meta)),
            )
            .take(IM_SESSIONS_MAX_ROWS)
            .collect();
        let mut options: Vec<MessageOption> = rows
            .iter()
            .map(|source| {
                // Label = `sid vendor (title)` (✓ prefixes the current
                // session), arranged sid → vendor → title — same `sid vendor`
                // opening as the text rows. The button carries the human name;
                // a long title is clipped to `SESSION_BUTTON_TITLE_MAX_COLS`
                // display cols so one verbose title can't widen every button
                // (the left-align padding below pads all labels to the widest).
                // Callback `data` is unchanged.
                let sid = source.sid();
                let marker = if current_sid.as_deref() == Some(sid) {
                    "✓ "
                } else if source.is_released() {
                    "💤 "
                } else {
                    ""
                };
                let mut label = format!("{marker}{sid} {}", source.vendor());
                let title = match source {
                    SessionRowSource::Resident(s) => self.session_title(s),
                    SessionRowSource::Released(_, meta) => meta.title.clone(),
                };
                if let Some(title) = title {
                    label.push_str(&format!(
                        " ({})",
                        truncate_cols(&title, SESSION_BUTTON_TITLE_MAX_COLS)
                    ));
                }
                MessageOption {
                    weight: Default::default(),
                    data: format!("nav:use:{sid}"),
                    label,
                    id: sid.to_string(),
                }
            })
            .filter(|o| o.data.len() <= TELEGRAM_CALLBACK_MAX)
            .collect();
        left_align_option_labels(&mut options);
        options
    }

    /// At the channel level of a channel that threads sessions, `/new …` and
    /// `/use <sid>` do not open a session in the command's place: they PRESET
    /// the conversation's next one, which the next top-level message starts
    /// (or continues) in its own thread — so the thread opens with that
    /// message, the session's natural title, and the preset stays visible in
    /// the channel above it. Validated now, so a typo answers at once.
    /// `None` = not a preset (any other chat or command).
    fn preset_next_session(&mut self, chat: &ChatKey, text: &str) -> Result<Option<String>> {
        if !self.at_threaded_channel_level(chat) {
            return Ok(None);
        }
        let mut parts = text.split_whitespace();
        let summary = match parts.next() {
            Some("/new") => {
                let args: Vec<&str> = parts.collect();
                let parsed = parse_new_command_args(&args)?;
                let project = self.require_current_project(chat)?;
                let mut summary = format!("⚙️ 下一个会话:{}", vendor_str(parsed.vendor));
                for facet in [
                    Some(parsed.role.as_str()).filter(|r| !r.is_empty()),
                    parsed.tuning.model.as_deref(),
                    parsed.tuning.effort.as_deref(),
                    parsed.tuning.mode.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    summary.push_str(&format!(" · {facet}"));
                }
                format!("{summary} · 项目 {project}\n在频道里发第一句话即开始,它就是这个会话线程的开头。")
            }
            Some("/use") => {
                let Some(sid) = parts.next().filter(|_| parts.next().is_none()) else {
                    return Err(anyhow!("用法: /use <sid>"));
                };
                if !self.chat_can_access_sid(chat, sid) {
                    return Ok(Some(format!("unknown session for this chat: {sid}")));
                }
                let title = self
                    .sessions
                    .get(sid)
                    .and_then(|s| self.session_title(s))
                    .or_else(|| {
                        self.find_meta_for_sid(sid)
                            .ok()
                            .and_then(|(_, _, m)| m.title)
                    });
                let title = title.map(|t| format!(" ({})", truncate_cols(&t, 40)));
                format!(
                    "⚙️ 下一条消息继续 {sid}{}\n在频道里发一句话,即把它带进这条新线程。",
                    title.unwrap_or_default()
                )
            }
            _ => return Ok(None),
        };
        self.next_session_presets
            .insert(chat.focus_key(), text.trim().to_string());
        Ok(Some(summary))
    }

    /// The models `vendor` last reported (the advisory catalog), plus its
    /// default; a pick presets the next session to it.
    fn emit_model_picker(&self, chat: &ChatKey, vendor: &str) {
        if parse_vendor(vendor).is_err() {
            return;
        }
        // A model with an effort axis goes on to pick it (`effort:`); one
        // without presets at once (`new:`) — never a menu that does nothing.
        let step = |model: Option<&str>| {
            let spec = match model {
                Some(model) => format!("{vendor}:{model}"),
                None => vendor.to_string(),
            };
            let verb = if self.effort_ladder(vendor, model).is_empty() {
                "new"
            } else {
                "effort"
            };
            format!("{verb}:{spec}")
        };
        let mut options = vec![action_option(
            &step(None),
            &format!("{vendor} · 默认模型"),
            OptionWeight::Normal,
        )];
        if let Some(paths) = self.project_paths.as_ref() {
            let catalog = patele_core::model_catalog::load_model_catalog_in(&paths.root);
            if let Some(found) = catalog.0.get(vendor) {
                for model in &found.models {
                    let label = model
                        .display_name
                        .clone()
                        .unwrap_or_else(|| model.id.clone());
                    options.push(action_option(
                        &step(Some(&model.id)),
                        &label,
                        OptionWeight::Normal,
                    ));
                }
            }
        }
        // Telegram caps callback data at 64 bytes; a pathological id drops out.
        options.retain(|o| o.data.len() <= TELEGRAM_CALLBACK_MAX);
        self.emit_list_options(chat, format!("🧠 {vendor} 的模型:"), options);
    }

    /// Reasoning-effort levels to offer for `vendor`'s `model` (`None` = its
    /// default): the model's own declared set when it has one, else the
    /// vendor's ladder — the web composer's rule (`effortRowsFor`), so both
    /// doors offer the same levels. Advisory like the model list: the vendor
    /// owns the verdict on whatever is picked. Tokens that cannot ride a
    /// button (`:` or whitespace) are left out. Empty = no effort axis.
    fn effort_ladder(&self, vendor: &str, model: Option<&str>) -> Vec<String> {
        let Some(paths) = self.project_paths.as_ref() else {
            return Vec::new();
        };
        let own = model.and_then(|id| {
            patele_core::model_catalog::load_model_catalog_in(&paths.root)
                .0
                .get(vendor)?
                .models
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.efforts.clone())
                .filter(|efforts| !efforts.is_empty())
        });
        let mut ladder = own.unwrap_or_else(|| {
            patele_core::model_catalog::supported_efforts_in(&paths.root, vendor)
        });
        ladder.retain(|e| !e.contains(':') && !e.contains(char::is_whitespace));
        ladder
    }

    /// The step after a model pick: how hard it should think. Default first
    /// (wires nothing, exactly like picking no effort), then the ladder; a tap
    /// presets the next session with both.
    fn emit_effort_picker(&self, chat: &ChatKey, vendor: &str, model: Option<&str>) {
        if parse_vendor(vendor).is_err() {
            return;
        }
        let spec = match model {
            Some(model) => format!("{vendor}:{model}"),
            None => vendor.to_string(),
        };
        let mut options = vec![action_option(
            &format!("new:{spec}"),
            "默认 effort",
            OptionWeight::Normal,
        )];
        for effort in self.effort_ladder(vendor, model) {
            options.push(action_option(
                &format!("new-effort:{effort}:{spec}"),
                &effort,
                OptionWeight::Normal,
            ));
        }
        options.retain(|o| o.data.len() <= TELEGRAM_CALLBACK_MAX);
        self.emit_list_options(
            chat,
            format!("🧠 {vendor} · {} 的 effort:", model.unwrap_or("默认模型")),
            options,
        );
    }

    /// Deliver a command's `reply` with its next step. Where the channel
    /// renders buttons the step is a row of buttons under the reply, sent
    /// through the event sink (so no inline reply comes back); elsewhere it is
    /// the footer line [`NextStep::hint`]. The web console gets neither.
    fn reply_with_next_step(
        &self,
        chat: &ChatKey,
        mut reply: String,
        step: Option<NextStep>,
    ) -> Vec<String> {
        let Some(step) = step.filter(|_| chat.channel != "web") else {
            return vec![reply];
        };
        if self.channel_supports_buttons(&chat.channel) {
            let options = self.next_step_options(chat, step);
            if !options.is_empty() {
                self.emit_list_options(chat, reply, options);
                return Vec::new();
            }
        }
        if let Some(hint) = step.hint() {
            append_next_hint(&mut reply, hint);
        }
        vec![reply]
    }

    /// The buttons for a [`NextStep`]: a session's controls (status, model,
    /// interrupt) when the chat has one, the session/project lists, or the
    /// main menu.
    fn next_step_options(&self, chat: &ChatKey, step: NextStep) -> Vec<MessageOption> {
        use OptionWeight::{Minor, Normal, Primary};
        let lists = |weight| {
            vec![
                action_option("sessions", "🧵 会话", weight),
                action_option("projects", "📁 项目", weight),
            ]
        };
        match step {
            NextStep::Session | NextStep::SessionControls => {
                if self.current_session.contains(chat) {
                    // Status, model and effort (thinking level) are what a
                    // thread reaches for; interrupt is easy to regret, so it
                    // is the smallest, last button.
                    let mut controls = vec![
                        action_option("status", "📊 状态", Primary),
                        action_option("model", "🧠 模型", Primary),
                        action_option("effort", "🎚️ 思考", Primary),
                    ];
                    controls.extend(lists(Normal));
                    controls.push(action_option("interrupt", "⏹ 中断", Minor));
                    controls
                } else {
                    lists(Primary)
                }
            }
            NextStep::Sessions => lists(Primary),
            NextStep::Preset => vec![
                action_option("preset", "🧠 模型", Primary),
                action_option("projects", "📁 项目", Primary),
            ],
            // At a threaded channel's level a session is chosen BEFORE its
            // first message: pick the project and the next session's model.
            NextStep::Menu if self.at_threaded_channel_level(chat) => vec![
                action_option("projects", "📁 项目", Primary),
                action_option("preset", "🧠 模型", Primary),
                action_option("sessions", "🧵 会话", Normal),
                action_option("status", "📊 状态", Normal),
            ],
            NextStep::Menu => vec![
                action_option("projects", "📁 项目", Primary),
                action_option("sessions", "🧵 会话", Primary),
                action_option("status", "📊 状态", Normal),
                action_option("new:pi", "＋ pi", Normal),
            ],
        }
    }

    /// A thread whose first message just spawned its session opens with a
    /// one-line header and that session's controls, so status / model /
    /// interrupt are a tap away for the rest of the thread. Threads only: a
    /// single-stream chat has no "top of the session" to put them at.
    fn announce_thread_session(&self, chat: &ChatKey, sid: &str) {
        if chat.thread.is_none() || !self.channel_supports_buttons(&chat.channel) {
            return;
        }
        let Some(session) = self.sessions.get(sid) else {
            return;
        };
        let header = format!(
            "🧵 会话 {sid} · 项目 {} · {}",
            session.project,
            vendor_str(session.vendor)
        );
        self.emit_list_options(
            chat,
            header,
            self.next_step_options(chat, NextStep::Session),
        );
    }

    /// Emit a picker message (a project/session list) carrying inline `options`
    /// to a button-capable channel, via the user-signal sink.
    /// Delivers text + buttons as ONE message
    /// (`spawn_gateway_event_consumer` calls `.with_options`), so the caller
    /// returns no separate inline reply.
    fn emit_list_options(&self, chat: &ChatKey, content: String, options: Vec<MessageOption>) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!("gateway-picker-{}-{nanos}", chat.chat_id),
            channel: chat.channel.clone(),
            chat_id: chat.chat_id.clone(),
            thread_ts: chat.thread.clone(),
            content,
            kind: GatewayEventKind::Answer,
            attachments: Vec::new(),
            options,
            status: None,
            sid: None,
            slug: None,
        });
    }

    /// Scaffold a patele project at `raw_path`, register it in
    /// `config.yaml`, and make it addressable by `/cd <slug>` in this
    /// running daemon. `raw_path` may be `~`-relative; it must resolve to
    /// an absolute directory (existing repos are adopted in place, empty
    /// dirs are created — `create_project` leaves user files
    /// alone). Requires [`Gateway::enable_project_creation`].
    fn create_project(
        &mut self,
        chat: &ChatKey,
        slug: &str,
        raw_path: &str,
        owner: Option<&str>,
    ) -> Result<String> {
        let paths = self
            .project_paths
            .clone()
            .ok_or_else(|| anyhow!("project creation is not configured on this daemon"))?;
        let slug = validate_slug_format(slug)?;
        // (v0.8.5) Detect a slug already registered in config.yaml even if it's
        // not yet in our in-memory cache, so /newproject can't clobber it.
        self.ensure_project_loaded(&slug);
        if self.projects.contains_key(&slug) {
            return Err(anyhow!("project already exists: {slug}"));
        }
        let abs = expand_project_path(raw_path)?;
        // v0.8.18 柱2 — the creating chat is recorded as owner (explicit field;
        // NOT path-derived). One shared creation path (issue #222): scaffold,
        // owner stamp and config.yaml registration happen together.
        let created = create_project(
            &paths,
            &NewProject {
                slug: &slug,
                dir: &abs,
                team: None,
                owner,
            },
        );
        if let Err(err) = created {
            // One directory is one project (#239): a directory this chat can
            // already see is where it wanted to work, so switch there; another
            // owner's reads like any refusal and names nothing.
            let Some(taken) = err.downcast_ref::<patele_core::ProjectDirTaken>() else {
                return Err(err.context(format!("create project {slug} at {}", abs.display())));
            };
            let existing = taken.slug.clone();
            self.ensure_project_loaded(&existing);
            if !self.can_see_project(chat, &existing) {
                return Err(anyhow!("{} 已被其他项目使用,不能再建项目", abs.display()));
            }
            let switched = self.change_project(chat, &existing)?;
            return Ok(format!(
                "📁 {} 已是项目 {existing},没有再建新项目\n   {switched}",
                abs.display()
            ));
        }
        self.register_project(slug.clone(), abs.clone());
        // Switch the creating chat INTO the new project (mirror `/cd`): point its
        // `current_project` at the fresh slug and clear the active session — a
        // brand-new project owns none, so `adopt_session_in_project` returns
        // `None` and removes the stale pointer, making the next message spawn a
        // `cto` session HERE rather than in the chat's previous project.
        self.current_project.set(chat, slug.clone());
        self.adopt_session_in_project(chat, &slug);
        if let Err(err) = self.persist_routing() {
            tracing::warn!(error = %err, "patele-im: persist after /newproject failed");
        }
        Ok(format!(
            "✅ 已创建并切换到 {slug}\n   📁 {}\n   发条消息即在此开一个会话(或 /new)",
            abs.display()
        ))
    }

    async fn ensure_current_session(&mut self, chat: &ChatKey) -> Result<()> {
        match self.plan_ensure_current_session(chat)? {
            EnsureSessionOutcome::AlreadyHasSession => Ok(()),
            EnsureSessionOutcome::Spawn(plan) => {
                let thread = match Self::spawn_for_new_session_plan(&plan).await {
                    Ok(thread) => thread,
                    Err(err) => {
                        self.forget_principal(&plan.id);
                        return Err(err.into());
                    }
                };
                let outcome = self
                    .apply_new_session(*plan, thread, None, false, None)
                    .await?;
                self.announce_thread_session(chat, &outcome.id);
                self.drain_and_dispatch_pending_turns(&outcome.id).await;
                Ok(())
            }
        }
    }

    /// v0.8.x (concurrency review §4.1 P1) — the sync half of
    /// `ensure_current_session`: decide whether this chat needs a brand-new
    /// implicit session and, if so, build its [`NewSessionPlan`] WITHOUT
    /// awaiting the spawn. Same decision tree as the pre-fold
    /// `ensure_current_session` (single-template auto-spawn / ambiguous
    /// multi-template error / default `cto`), just stopping short of the
    /// slow await so [`Gateway::handle_message_shared`] can drop the gateway
    /// lock before running it.
    fn plan_ensure_current_session(&mut self, chat: &ChatKey) -> Result<EnsureSessionOutcome> {
        if self.current_session.contains(chat) {
            return Ok(EnsureSessionOutcome::AlreadyHasSession);
        }
        let templates = self.templates_for_chat(chat);
        if templates.len() == 1 {
            // A single registered bot template spawns on demand — UNLESS the
            // user explicitly `/cd`'d to a different project. An explicit `/cd`
            // target wins over the template so the project switch is honoured:
            // fall through to a default `cto` agent in the requested project
            // rather than silently dragging the message back into the bot's
            // project. (Tradeoff: the bot's role/vendor are not reused once you
            // `/cd` off its project.)
            let template = templates[0].clone();
            let cd_elsewhere = self
                .current_project
                .get(chat)
                .is_some_and(|p| p != template.project);
            if !cd_elsewhere {
                // Mirrors `start_template_session`'s pre-spawn mutation: switching
                // INTO the bot's project happens regardless of whether the spawn
                // itself later runs inline or with the lock dropped.
                self.current_project.set(chat, template.project.clone());
                let plan = self.plan_new_session(
                    chat.clone(),
                    template.project,
                    template.vendor,
                    template.role,
                    template.handle,
                    // Template-spawned sessions are skip (the route template has
                    // no mode field; HITL is opt-in per session, not per route).
                    PermissionMode::Skip,
                    // Template sessions default to the stream-json protocol.
                    SessionProtocol::StreamJson,
                    SpawnTuning::default(),
                )?;
                return Ok(EnsureSessionOutcome::Spawn(Box::new(plan)));
            }
        }
        if templates.len() > 1 {
            let mut handles: Vec<String> = templates.iter().map(|t| t.handle.clone()).collect();
            handles.sort();
            handles.dedup();
            return Err(anyhow!(format_ambiguous_dm_reply(&handles)));
        }
        let project = self.require_current_project(chat)?;
        let plan = self.plan_new_session(
            chat.clone(),
            project,
            AgentVendor::Pi,
            // v0.9.0 W2 (F6.1) — engine neutralization: the implicit
            // first-message spawn is ROLELESS (empty role omits `--agent`; the
            // bare vendor reads the project AGENTS.md as its brain).
            // patele seeds no persona; orchestration lives in user space / hub.
            String::new(),
            String::new(),
            // Implicit first-message spawn stays skip — HITL is opt-in via
            // `/new … hitl` / API / agent.
            PermissionMode::Skip,
            // v0.8.11 E2 — defaults to the stream-json protocol (a pure chat
            // session with no terminal needs).
            SessionProtocol::StreamJson,
            SpawnTuning::default(),
        )?;
        Ok(EnsureSessionOutcome::Spawn(Box::new(plan)))
    }

    /// Build the `/new` receipt. v0.8.8 F1 — every `/new` mints a fresh sid
    /// Format the `/new` confirmation. Every new session runs with the
    /// single `skip` permission mode (approval prompting was removed).
    fn new_session_receipt(outcome: &StartOutcome) -> String {
        format!("created session {}", outcome.id)
    }

    async fn start_template_session(
        &mut self,
        owner: ChatKey,
        template: GatewayRouteTemplate,
    ) -> Result<String> {
        self.current_project.set(&owner, template.project.clone());
        self.start_session(
            owner,
            template.project,
            template.vendor,
            template.role,
            template.handle,
            // Template-spawned sessions are skip (the route template has no
            // mode field; HITL is opt-in per session, not per route).
            PermissionMode::Skip,
            // Template sessions default to the stream-json protocol.
            SessionProtocol::StreamJson,
            SpawnTuning::default(),
        )
        .await
        .map(|o| o.id)
    }

    // v0.8.11 E2 — the spawn axes (vendor / role / permission_mode /
    // protocol) are all independent session attributes; a param-bag struct
    // would just move the same 7 fields behind one name. Keep the flat
    // signature (the 4 callers pass them positionally).
    #[allow(clippy::too_many_arguments)]
    async fn start_session(
        &mut self,
        owner: ChatKey,
        project: String,
        vendor: AgentVendor,
        role: String,
        handle: String,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        tuning: SpawnTuning,
    ) -> Result<StartOutcome> {
        let (host, wire_slug) = self.project_host_binding(&project)?;
        // v0.8.24 Track D — remote-host gate BEFORE minting a sid: offline /
        // terminal-on-remote / unknown host all fail without creating a
        // session (red line: never kill / never half-create). v0.9.0 W3
        // (G9) additionally gates on the satellite having `project`
        // registered, and returns the exec-bridge target for an online host.
        let host_target = crate::remote_host::prepare_host_for_spawn(
            self.project_paths.as_ref().map(|p| p.root.as_path()),
            &host,
            &wire_slug,
            vendor,
            protocol,
            self.remote_host_proxy.as_ref(),
        )
        .await?;
        // v0.8.x (concurrency review §4.1 P1) — split into plan (sync) / spawn
        // (the slow `start_thread` await) / apply (sync), same shape as the
        // meta-rebuild trio (`plan_session_rebuild` / `spawn_for_plan` /
        // `apply_rebuilt_session`). This caller composes all three inline
        // (unchanged behavior/lock-scope: every existing `start_session`
        // caller still awaits the spawn under whatever lock IT holds);
        // `Gateway::handle_message_shared` is the one caller that instead
        // drops the gateway lock between `plan_new_session` and
        // `spawn_for_new_session_plan`.
        let mut plan = self.plan_new_session(
            owner,
            project,
            vendor,
            role,
            handle,
            permission_mode,
            protocol,
            tuning,
        )?;
        plan.remote = host_target.remote;
        let thread = match Self::spawn_for_new_session_plan(&plan).await {
            Ok(thread) => thread,
            Err(err) => {
                self.forget_principal(&plan.id);
                return Err(err.into());
            }
        };
        let outcome = self
            .apply_new_session(plan, thread, None, false, None)
            .await?;
        self.drain_and_dispatch_pending_turns(&outcome.id).await;
        Ok(outcome)
    }

    /// v0.8.x (concurrency review §4.1 P1) — the sync half of `start_session`:
    /// resolve the project/role/model, mint the fresh monotonic sid + secret
    /// (durable BEFORE use — red line: sid never reused), and select the
    /// adapter. No `.await` at all, so a caller can run this under the
    /// gateway lock and then drop it before the slow spawn.
    #[allow(clippy::too_many_arguments)]
    fn plan_new_session(
        &mut self,
        reply_to: ChatKey,
        project: String,
        vendor: AgentVendor,
        role: String,
        handle: String,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        tuning: SpawnTuning,
    ) -> Result<NewSessionPlan> {
        // v0.8.8 F1 — sessions are now keyed by sid, NOT (project, role): the
        // pane/--name/turns/marker all key on `s<N>`, so one (project, role) can
        // host multiple INDEPENDENT sessions (each its own pane + transcript).
        // `/new` (and the API / cto-spawn) therefore ALWAYS mints a fresh sid —
        // no (project, role) dedup here. (The spawn-storm guard is NOT this
        // dedup: it is `ensure_current_session`'s `contains_key` early-return,
        // which only spawns a session for a plain message when the chat has none
        // — that is untouched, so plain-message reuse is preserved while `/new`
        // mints fresh.) `permission_mode` is honored as requested on every fresh
        // spawn (no reuse path that could silently downgrade hitl→skip).
        //
        // (v0.8.8 bug-fix) A project registered via REST `POST /projects` (or
        // `patele init`) AFTER the daemon started lands in config.yaml but not
        // yet in the in-memory `projects` cache, so sync from the registry SoT
        // before the lookup — same `ensure_project_loaded` `/cd` uses. Without
        // it the web "new project → new session" flow fails "unknown project"
        // immediately after a successful project create.
        self.ensure_project_loaded(&project);
        let cwd = self
            .projects
            .get(&project)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project: {project}"))?;
        let (host, wire_slug) = self.project_host_binding(&project)?;
        crate::remote_host::ensure_vendor_host_supported(vendor, &host)?;
        // v0.8.7 (FIX-2) — reject a role with no `.claude/agents/<role>.md`
        // BEFORE allocating a session id or spawning, so any create path (web /
        // API / IM `/new` / cto-dispatch) that names an unseeded persona fails
        // fast with a clear hint instead of spawning `pi --agent <undefined>`
        // → a live-but-brainless pane that never produces a forwardable turn
        // (the original `assistant` web-default bug). Done before the
        // `next_session += 1` bump so a rejected create doesn't burn an `s{n}`.
        // This is the same `read_role` existence check `/role`
        // (switch_current_role) already applies; here it guards creation. See
        // `ensure_role_exists` for the test-dir exemption.
        let role_detail = ensure_role_exists(&cwd, &role)?;
        // v0.8.24 A-U3 — an explicit composer choice beats the role's
        // `model:` frontmatter; effort has no role-level default.
        let tuning = tuning.normalized();
        let model_id = tuning.model.or_else(|| {
            // Pi owns a vendor-specific `pi.model` frontmatter key. Passing
            // the generic role model through SpawnCtx would make it look like
            // an explicit caller choice and incorrectly outrank that key.
            (vendor != AgentVendor::Pi)
                .then(|| role_model_id(role_detail.as_ref()))
                .flatten()
        });
        let effort = tuning.effort;
        let mode = tuning.mode;
        self.next_session += 1;
        // Make the counter durable BEFORE the sid is used (a later spawn failure
        // then leaves a harmless gap, never a reused sid — red line: monotonic).
        self.persist_next_sid()?;
        let id = format!("s{}", self.next_session);
        let generation = self.next_live_generation();
        self.new_session_reservations.insert(id.clone(), generation);
        // v0.8.8 F2 — roleless(空 role)session 的 handle 默认会随 role 一起变空,
        // 而空 handle 会让 @handle 路由(session_by_handle / template_by_handle)
        // 误匹配/互撞。空 handle 时回退到 sid(全局唯一,绝不撞),保证 @handle
        // 寻址始终非空且确定。非空 handle(常规 role)原样保留。
        let handle = if handle.is_empty() {
            id.clone()
        } else {
            handle
        };
        // v0.8.7 review-fix (R-M1) — mint the per-session cto-gate secret and
        // inject it into the pane env (`PATELE_CHAT_SECRET`) at spawn so the
        // in-pane stdio forwarder can authenticate `session_*` calls against
        // this session's stored secret instead of a spoofable plaintext role.
        let secret = patele_core::session_secret::mint();
        // The vendor is handed this secret as part of the spawn and USES it
        // before the spawn returns (Pi dials `/mcp` inside `session/new`;
        // Pi's bridge blocks `session_start` on `initialize` + `tools/list`).
        // Registering it only at apply made those handshakes authenticate
        // against a session that did not exist yet — a 401 the vendor answers
        // by burning its 30s MCP startup timeout, on EVERY managed spawn.
        self.principals.reserve(
            &id,
            &secret,
            crate::principals::PrincipalFacts::new(&project, &role, 0),
        );
        // …with the delegation lineage and the `tools` face still unknown here
        // — a caller that customizes the plan re-stamps them through
        // `restamp_plan_principal` before the vendor process starts.
        let adapter = (self.adapter_factory)(vendor, protocol);
        // Ownership is decided HERE, the one sync core every fresh spawn funnels
        // through (IM `/new` → `start_session`, REST `POST …/sessions` →
        // `create_session_api_tuned`, MCP `agent` →
        // `create_delegated_session`), so a future entry inherits it for free
        // instead of needing its own patch. project 是归属单元, session 继承: a
        // tenant-owned project stamps its own principal even when a fleet-wide
        // admin or an ambient agent does the spawning; operator-owned and
        // unowned projects have no principal, so the caller's canonical identity
        // still owns (keeping separate admin IM chats apart). `reply_to` is NOT
        // touched — owner is the resource identity, reply_to the concrete
        // delivery frontend, and a tenant's own bot must keep its IM route.
        let owner = self
            .tenant_project_owner(&project)
            .unwrap_or_else(|| canonical_owner(&reply_to));
        Ok(NewSessionPlan {
            generation,
            id,
            owner,
            reply_to,
            project,
            vendor,
            role,
            handle,
            permission_mode,
            protocol,
            host,
            wire_slug,
            secret,
            cwd,
            model_id,
            effort,
            mode,
            adapter,
            parent_sid: None,
            spawned_by_role: None,
            delegation_depth: 0,
            title: None,
            tool_face: None,
            remote: None,
            patele_root: self.project_paths.as_ref().map(|paths| paths.root.clone()),
            remote_proxy: self.remote_host_proxy.clone(),
        })
    }

    /// Re-stamp a customized plan's principal record — the LAST thing a spawn
    /// path does before the vendor process starts.
    ///
    /// `plan_new_session` mints the principal with identity only, because the
    /// delegation lineage and the `tools` face are decided by the caller after
    /// it returns. The child's MCP client fetches `tools/list` ONCE, during
    /// startup, and that request beats `meta.json` to disk by seconds
    /// (measured 2026-08-31), so the face has to be true in memory here or it
    /// is not true at all for the life of that process.
    fn restamp_plan_principal(&self, plan: &NewSessionPlan) {
        self.principals.amend(
            &plan.id,
            crate::principals::PrincipalFacts {
                slug: plan.project.clone(),
                role: plan.role.clone(),
                depth: plan.delegation_depth,
                tool_face: plan.tool_face.clone(),
                parent_sid: plan.parent_sid.clone(),
            },
        );
    }

    /// v0.8.x (concurrency review §4.1 P1) — the SLOW await for a
    /// [`NewSessionPlan`]. Self-less (no `&self`/`&mut self`) so a caller can
    /// run it with NO gateway lock held at all — mirrors [`Self::spawn_for_plan`].
    async fn spawn_for_new_session_plan(
        plan: &NewSessionPlan,
    ) -> Result<ThreadHandle, HarnessError> {
        let remote = if plan.remote.is_some() || plan.host == patele_core::LOCAL_HOST {
            plan.remote.clone()
        } else {
            crate::remote_host::regate_remote_host(
                plan.patele_root.as_deref(),
                &plan.host,
                &plan.wire_slug,
                plan.vendor,
                plan.protocol,
                plan.remote_proxy.as_ref(),
            )
            .await
            .map_err(|e| HarnessError::SpawnFailed(format!("remote host gate: {e:#}")))?
        };
        plan.adapter
            .start_thread(
                &AgentSpecBrief {
                    role: plan.role.clone(),
                },
                &SpawnCtx {
                    generation: plan.generation,
                    slug: plan.project.clone(),
                    sid: plan.id.clone(),
                    owner: plan.owner.identity(),
                    cwd: plan.cwd.clone(),
                    project_dir: plan.cwd.clone(),
                    extra_args: vec![],
                    model_id: plan.model_id.clone(),
                    effort: plan.effort.clone(),
                    mode: plan.mode.clone(),
                    permission_mode: plan.permission_mode,
                    secret: plan.secret.clone(),
                    remote,
                },
            )
            .await
    }

    /// Build the durable metadata for a fresh session without borrowing the
    /// gateway. Shared entry points run this filesystem-backed fingerprinting
    /// step before the short live-map apply lock.
    fn meta_for_new_session(
        plan: &NewSessionPlan,
        thread: &ThreadHandle,
        trigger: Option<&str>,
    ) -> SessionMeta {
        let now = chrono::Utc::now().to_rfc3339();
        let (role_sha, skills_sha) = (
            patele_harness::execution::experience::role_fingerprint(&plan.cwd, &plan.role),
            patele_harness::execution::experience::skills_fingerprint(&plan.cwd),
        );
        let trigger = trigger.map(str::to_string).unwrap_or_else(|| {
            let channel = plan.reply_to.channel.as_str();
            if channel == "web" || channel == "user" {
                "web".to_string()
            } else if channel == "mcp" || channel == "session" {
                "mcp".to_string()
            } else {
                "im".to_string()
            }
        });
        let mut meta = SessionMeta {
            model_pinned_generation: None,
            managed_by: Default::default(),
            stopped_at: None,
            sid: plan.id.clone(),
            slug: plan.project.clone(),
            vendor: plan.vendor,
            protocol: plan.protocol,
            role: plan.role.clone(),
            permission_mode: plan.permission_mode,
            owner: plan.owner.identity(),
            vendor_uuid: thread
                .raw_extras
                .get("vendor_uuid")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            model: plan.model_id.clone(),
            observed_model: None,
            effort: plan.effort.clone(),
            mode: plan.mode.clone(),
            host: plan.host.clone(),
            created_at: now.clone(),
            last_active: now,
            origin: SessionOrigin::Patele,
            title: None,
            title_source: None,
            tool_face: plan.tool_face.clone(),
            turn_count: 0,
            cost_usd: None,
            tokens_total: None,
            role_sha,
            skills_sha,
            trigger: Some(trigger),
            parent_sid: plan.parent_sid.clone(),
            spawned_by_role: plan.spawned_by_role.clone(),
            delegation_depth: plan.delegation_depth,
        };
        if let Some(title) = plan
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        {
            apply_title(&mut meta, title.to_string(), TitleSource::User);
        }
        meta
    }

    /// v0.8.x (concurrency review §4.1 P1) — the apply half after the spawn:
    /// insert the live [`GatewaySession`], persist routing + `meta.json`, and
    /// start its event pump. Mirrors `apply_rebuilt_session`'s shape.
    async fn apply_new_session(
        &mut self,
        plan: NewSessionPlan,
        thread: ThreadHandle,
        trigger: Option<&str>,
        capacity_checked: bool,
        prepared_meta: Option<SessionMeta>,
    ) -> Result<StartOutcome> {
        let meta =
            prepared_meta.unwrap_or_else(|| Self::meta_for_new_session(&plan, &thread, trigger));
        let NewSessionPlan {
            generation,
            id,
            owner,
            reply_to,
            project,
            vendor,
            role,
            handle,
            permission_mode,
            protocol,
            host,
            wire_slug: _,
            secret,
            cwd: _,
            model_id: _,
            effort: _,
            mode: _,
            adapter,
            parent_sid,
            spawned_by_role: _,
            delegation_depth,
            title: _,
            tool_face: _,
            remote: _,
            patele_root: _,
            remote_proxy: _,
        } = plan;
        let reservation_matches = self
            .new_session_reservations
            .get(&id)
            .is_some_and(|reserved| *reserved == generation);
        if !reservation_matches || self.sessions.contains_key(&id) {
            self.delegation_spawn_reservations.remove(&id);
            let orphan_adapter = Arc::clone(&adapter);
            tokio::spawn(async move {
                let _ = orphan_adapter.close_thread(&thread).await;
            });
            return Err(GatewayRequestError::SessionGenerationConflict(id).into());
        }
        self.new_session_reservations.remove(&id);
        self.delegation_spawn_reservations.remove(&id);
        let meta_project = project.clone();
        if !capacity_checked {
            let excluded = self.live_capacity_exclusions(&id, parent_sid.as_deref());
            self.ensure_live_capacity(&excluded).await;
        }
        // The session is live: the same secret now carries full authority
        // (`Spawning` only ever allowed tool-face discovery).
        self.principals.promote(
            &id,
            &secret,
            crate::principals::PrincipalFacts {
                slug: project.clone(),
                role: role.clone(),
                depth: delegation_depth,
                tool_face: meta.tool_face.clone(),
                parent_sid: parent_sid.clone(),
            },
        );
        self.sessions.insert(
            id.clone(),
            GatewaySession {
                generation,
                id: id.clone(),
                // v0.8.20 web↔IM convergence — owner is the canonical resource
                // identity while reply_to remains the concrete frontend route.
                owner,
                project,
                role,
                vendor,
                protocol,
                host: host.clone(),
                permission_mode,
                secret,
                handle,
                thread,
                adapter,
                visible_events: Arc::new(AtomicU64::new(0)),
                activity_events: Arc::new(AtomicU64::new(0)),
                reply_to: Arc::new(std::sync::Mutex::new(reply_to.clone())),
                pending_reaction: Arc::new(std::sync::Mutex::new(None)),
                turn_started_at: Arc::new(std::sync::Mutex::new(None)),
                steered_this_turn: Arc::new(AtomicBool::new(false)),
                tool_face_primed: Arc::new(AtomicBool::new(false)),
                resident_since: Instant::now(),
                last_event_at: Arc::new(std::sync::Mutex::new(None)),
                latest_activity: Arc::new(std::sync::Mutex::new(None)),
                watched_turn: Arc::new(std::sync::Mutex::new(None)),
                turn_origins: Arc::new(std::sync::Mutex::new(TurnOrigins::default())),
                parent_sid: parent_sid.clone(),
                delegation_depth,
            },
        );
        self.focus_session(&reply_to, id.clone());
        if !capacity_checked {
            self.persist_routing()?;
        }
        // Shared entry points persist after releasing the registry mutex.
        if !capacity_checked {
            if let Some(cwd) = self.projects.get(&meta_project) {
                if let Err(e) = self.persist_session_meta(cwd, &meta) {
                    tracing::warn!(sid = %id, err = %e, "failed to write session meta.json");
                }
            }
        }
        self.spawn_event_pump(&id);
        // Pending-turn drain is async (re-enters submit_resolved); the
        // async caller of apply_new_session must invoke
        // `drain_and_dispatch_pending_turns` after this returns.
        Ok(StartOutcome {
            id,
            // Fresh spawn ran with exactly the requested posture.
            permission_mode,
        })
    }

    /// Switch the chat's CURRENT session to run `role` (W1 `/role`). Role binds
    /// the persona (`--agent <role>`), so a role change re-spawns a fresh thread
    /// — close the old pane and start a new `--agent <role>` one, reusing the
    /// SAME gateway session id so `/use <sid>` keeps resolving. v0.8.8 F1 — the
    /// pane/--name key on the sid (not the role), so the re-spawn reuses the
    /// identical pane name; `start_session` no longer dedups, so the only reuse
    /// here is the deliberate same-sid identity.
    ///
    /// The target role is validated (name charset + `.claude/agents/<role>.md`
    /// existence under the session's project dir) BEFORE any teardown, so a bad
    /// or missing role is rejected with the live session left untouched rather
    /// than destroying the user's working pane on a failed re-spawn.
    async fn switch_current_role(&mut self, chat: &ChatKey, role: String) -> Result<String> {
        let sid = self
            .current_session
            .get(chat)
            .ok_or_else(|| anyhow!("/role 需要一个活动会话:先 /new 或发条消息再切换。"))?;
        let old = self
            .sessions
            .get(&sid)
            .ok_or_else(|| anyhow!("current session missing: {sid}"))?;
        // Already this role → no-op (a fresh re-spawn would needlessly drop
        // the live pane's context for no behavioral change).
        if old.role == role {
            return Ok(sid);
        }
        let project = old.project.clone();
        let vendor = old.vendor;
        // v0.8.7 W2 (DB.1) — preserve the session's permission posture across a
        // `/role` re-spawn (the new pane re-applies the same hitl/skip spawn
        // flag + hook install). Without capturing it here the fresh SpawnCtx
        // would default the session back to skip.
        let permission_mode = old.permission_mode;
        // v0.8.11 E2 — preserve the protocol axis across a `/role` re-spawn so
        // the same adapter is re-selected (a terminal session stays terminal,
        // a stream-json session stays stream-json).
        let protocol = old.protocol;
        let host = old.host.clone();
        let owner = old.owner.clone();
        // v0.9.0 W2 (F2) — a `/role` switch re-spawns the SAME sid, so it keeps
        // its delegation lineage (parent + depth are a property of the session,
        // not its persona). meta.json already carries them; mirror them here.
        let parent_sid = old.parent_sid.clone();
        let delegation_depth = old.delegation_depth;
        let old_thread = old.thread.clone();
        let old_adapter = Arc::clone(&old.adapter);
        // (v0.8.8 bug-fix) sync a possibly-registered-after-start project from
        // the config.yaml SoT before the lookup (mirrors start_session / `/cd`).
        self.ensure_project_loaded(&project);
        let cwd = self
            .projects
            .get(&project)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project: {project}"))?;

        // Validate the target role BEFORE touching the live session: a typo or
        // a role that has no `.claude/agents/<role>.md` would otherwise tear the
        // working pane down here and then fail to spawn `pi --agent <role>`,
        // silently destroying the user's chat. `read_role` resolves the role
        // file under the session's project dir (`cwd`, the same path the spawn
        // uses) and validates the name charset ([a-z0-9_-]); it returns `Err`
        // on a bad name (path-traversal etc.) and `Ok(None)` when the file is
        // absent — both mean "no such role", so we bail with a clear hint and
        // leave the session completely intact.
        let role_detail = match patele_core::read_role(&cwd, &role) {
            Ok(Some(detail)) => detail,
            Ok(None) | Err(_) => {
                return Err(anyhow!(
                    "role 不存在:.claude/agents/{role}.md 未找到;用 /role <已存在的角色>"
                ));
            }
        };
        // Tear down the old pane + its event pump before re-spawning so the
        // same-sid pane is recreated cleanly and no stale pump keeps draining
        // the retired transcript.
        if let Some(pump) = self.event_pumps.remove(&sid) {
            pump.abort();
        }
        let _ = old_adapter.close_thread(&old_thread).await;

        // v0.8.7 review-fix (R-M1) — a `/role` switch closes the old pane and
        // spawns a brand-new one, so mint a FRESH secret: the new pane's env
        // gets it, and the in-place record below stores the same value, keeping
        // pane-env and gate-map in lockstep.
        let secret = patele_core::session_secret::mint();
        // Capture before `cwd`/`role` are moved into the spawn + insert below —
        // needed to sync meta.json (the session SoT) with the new role (v0.8.21
        // Wave-2: a restart rebuilds from meta, so the role change must persist).
        let meta_dir = cwd.clone();
        let meta_role = role.clone();
        // Same helper, same precedence as every other re-spawn — only the
        // MODEL axis differs, and it says so in the type: `/role` re-derives
        // it from the new role's frontmatter (the point of the command) while
        // the effort belongs to the SESSION, not the role, and carries across.
        let (meta_tuning, mode) = match self.session_catalog.find_or_load(&sid, &self.projects) {
            Some(entry) => (
                RespawnMetaTuning::from_meta(&entry.meta),
                entry.meta.mode.clone(),
            ),
            None => (RespawnMetaTuning::default(), None),
        };
        let (model_id, effort) = respawn_tuning(
            &cwd,
            &sid,
            RespawnModel::FromRole(role_model_id(Some(&role_detail))),
            &meta_tuning,
        );
        // Mint the new THREAD's generation BEFORE the spawn: the adapter stamps
        // it onto every observation this thread persists, and the meta pin
        // below records it (`docs-local/issues/#14②`).
        let generation = self.next_live_generation();
        let (adapter, thread) = self
            .spawn_session_thread(
                vendor,
                protocol,
                &role,
                &project,
                &sid,
                &owner,
                cwd,
                model_id.clone(),
                effort.clone(),
                mode.clone(),
                permission_mode,
                secret.clone(),
                &host,
                generation,
            )
            .await?;
        // Replace the record in place: same sid, new role/handle/thread, fresh
        // pane counters; replies route back to the owner (the chat that drives
        // it), matching `start_session` — in the thread this `/role` was typed
        // in, on a channel that threads sessions.
        let reply_to = self.with_bound_thread(owner.clone(), &sid);
        self.sessions.insert(
            sid.clone(),
            GatewaySession {
                generation,
                id: sid.clone(),
                owner: owner.clone(),
                project,
                role: role.clone(),
                vendor,
                protocol,
                host,
                permission_mode,
                secret,
                handle: role,
                thread,
                adapter,
                visible_events: Arc::new(AtomicU64::new(0)),
                activity_events: Arc::new(AtomicU64::new(0)),
                reply_to: Arc::new(std::sync::Mutex::new(reply_to)),
                pending_reaction: Arc::new(std::sync::Mutex::new(None)),
                turn_started_at: Arc::new(std::sync::Mutex::new(None)),
                steered_this_turn: Arc::new(AtomicBool::new(false)),
                tool_face_primed: Arc::new(AtomicBool::new(false)),
                resident_since: Instant::now(),
                last_event_at: Arc::new(std::sync::Mutex::new(None)),
                latest_activity: Arc::new(std::sync::Mutex::new(None)),
                watched_turn: Arc::new(std::sync::Mutex::new(None)),
                turn_origins: Arc::new(std::sync::Mutex::new(TurnOrigins::default())),
                parent_sid,
                delegation_depth,
            },
        );
        self.focus_session(chat, sid.clone());
        self.persist_routing()?;
        // v0.8.21 Wave-2 — keep meta.json (the session SoT) in sync: `/role`
        // changed the role, so a daemon restart must rebuild at the NEW role.
        // The rest of the descriptor (vendor/uuid/owner/origin) is unchanged
        // (same sid ⇒ same deterministic vendor uuid). Best-effort.
        // v0.9 T5 — re-snapshot role_sha for the new role (spawn-time semantics).
        if let Some(mut meta) = self
            .session_catalog
            .find_or_load(&sid, &self.projects)
            .map(|entry| entry.meta)
        {
            meta.role = meta_role.clone();
            meta.model = model_id;
            meta.effort = effort;
            meta.mode = mode;
            // `/role` chose the model from a REQUEST (the new role's
            // frontmatter), so the observation in `status.json` — the model
            // this command just overrode — must not outrank it until the NEW
            // thread reports one of its own. Record which generation that is,
            // here in the file the gateway owns. Nothing is written to
            // `status.json` from this side and nothing has to be stopped: an
            // observation simply does not count for the model until it is
            // stamped with this generation or later (issue #14②).
            meta.model_pinned_generation = Some(generation);
            meta.role_sha =
                patele_harness::execution::experience::role_fingerprint(&meta_dir, &meta_role);
            meta.skills_sha = patele_harness::execution::experience::skills_fingerprint(&meta_dir);
            meta.last_active = chrono::Utc::now().to_rfc3339();
            let _ = self.persist_session_meta(&meta_dir, &meta);
        }
        self.spawn_event_pump(&sid);
        Ok(sid)
    }

    /// Bind `chat` (a thread, on a channel that threads sessions) to `sid`.
    /// The ONE writer of `current_session`: a session lives in one thread of
    /// a conversation ([`FocusRoutes::set`]), so a thread it leaves is told —
    /// otherwise the human keeps writing there and gets a fresh session with
    /// no idea why.
    fn focus_session(&self, chat: &ChatKey, sid: impl Into<String>) {
        let sid = sid.into();
        for left in self.current_session.set(chat, sid.clone()) {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            self.emit_user_signal(GatewayEvent {
                interim: false,
                id: format!("gateway-moved-{sid}-{nanos}"),
                channel: left.channel.clone(),
                chat_id: left.chat_id.clone(),
                thread_ts: left.thread.clone(),
                content: format!(
                    "↪ {sid} moved to another thread. This thread has no session now — your next message here starts a new one."
                ),
                kind: GatewayEventKind::Answer,
                attachments: Vec::new(),
                options: Vec::new(),
                status: None,
                sid: None,
                slug: None,
            });
        }
    }

    fn emit_user_signal(&self, event: GatewayEvent) {
        if let Some(tx) = self.event_sink.clone() {
            let _ = tx.send(event);
        } else {
            let _ = self.events_broadcast.send(event);
        }
    }

    /// v0.8.24 F5 — after a session becomes live, drain any cold-start
    /// pending turns (FIFO) and re-submit them through the normal path.
    /// Returns the turn ids of successfully submitted drained turns (order
    /// preserved) so a not-live submit can surface a real id to callers.
    async fn drain_and_dispatch_pending_turns(&mut self, session_id: &str) -> Vec<String> {
        let (project, chat, owner) = {
            let Some(session) = self.sessions.get(session_id) else {
                return Vec::new();
            };
            let chat = session
                .reply_to
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_else(|| session.owner.clone());
            (session.project.clone(), chat, session.owner.clone())
        };
        let _ = owner;
        let Some(cwd) = self.projects.get(&project).cloned() else {
            return Vec::new();
        };
        let pending = match crate::pending_turns::drain_pending_turns(&cwd, session_id) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(sid = %session_id, error = %e, "drain pending_turns failed");
                self.emit_sid_answer(session_id, 0, format!(
                    "Pending input could not be resumed: {e:#}. The queue file was retained; repair it before retrying."
                ));
                return Vec::new();
            }
        };
        if pending.is_empty() {
            return Vec::new();
        }
        let mut ids = Vec::new();
        for turn in pending {
            // v0.10.1 — the queue carries who asked (`internal`); the drain used
            // to relabel every row internal, which made a human's queued
            // question look unasked-for on the delivery side.
            let origin = if turn.intent.internal {
                TurnOrigin::Internal
            } else {
                TurnOrigin::User
            };
            // Box::pin: drain ↔ submit_resolved are mutually recursive when
            // a not-live submit enqueues then drains (async recursion needs
            // indirection for a finite future type).
            // The first line may open a turn while later lines queue or steer.
            // Origin alone cannot distinguish tasks from notifications: even
            // a caller with no delegation principal can explicitly queue work.
            match Box::pin(self.submit_resolved(
                &chat,
                session_id,
                "",
                turn.text,
                TurnIntent::routed(origin, turn.intent.routing),
                turn.literal,
            ))
            .await
            {
                Ok(SubmitResult::Turn { id, .. }) => ids.push(id),
                Ok(SubmitResult::Directive(_)) => {}
                Ok(SubmitResult::Queued { id, .. }) => {
                    // The body came back between drain and submit (rare);
                    // the turn is back in the FIFO, not lost.
                    tracing::info!(sid = %session_id, %id, "pending turn re-queued behind a detached body");
                }
                Err(e) => {
                    tracing::warn!(
                        sid = %session_id,
                        error = %e,
                        "dispatch pending turn failed"
                    );
                }
            }
        }
        ids
    }

    fn spawn_event_pump(&mut self, session_id: &str) {
        if self.event_pumps.contains_key(session_id) {
            return;
        }
        let Some(tx) = self.event_sink.clone() else {
            return;
        };
        let Some(session) = self.sessions.get(session_id).cloned() else {
            return;
        };
        // v0.8.8 F1 — 捕获项目根供 detached pump 写 turns.jsonl(生产唯一 live
        // writer:历史 read 侧从 `.patele/chat/<sid>/turns.jsonl` 取,没有这个写
        // 入 SPA/collect 历史永远为空)。spawn-on-demand 时项目已 register,缺失
        // 才退化(pump 仍跑、只是不落盘),所以 None 不阻断 ANSWER 投递。
        let project_dir = self.projects.get(&session.project).cloned();
        // v0.8.11 E4 — stream-json sessions have NO chat-progress hooks, so the
        // pump is their only progress.jsonl writer (the E1 "直写 progress" intent).
        // Capture the path so the pump can mirror turn boundaries for them; tmux
        // sessions get these from their Stop hook (gated on protocol below).
        let progress_path = self
            .project_paths
            .as_ref()
            .map(|paths| paths.progress_jsonl(&session.project));
        let mirror_paths = self.project_paths.clone();
        let progress_projection = self.progress_projection.clone();
        // v0.9 T5 — spawn-time fingerprints for experience.jsonl (do NOT re-read
        // meta.json per turn). Missing meta → None digests.
        let (pump_role_sha, pump_skills_sha) = self
            .session_catalog
            .get(&session.id)
            .map(|entry| entry.meta)
            .map(|m| (m.role_sha, m.skills_sha))
            .unwrap_or((None, None));
        let session_catalog = Arc::clone(&self.session_catalog);
        let session_id = session.id.clone();
        let pump_key = session_id.clone();
        // v0.8.10 routing-isolation — read handle to the chat→focus map so the
        // detached pump can label out-of-band answers/errors (events from a
        // session that is no longer the chat's current focus).
        let current_session = self.current_session.clone();
        // v0.9.0 W2 (F2) — signal completed child turns to the delegation
        // notifier (the pump is detached + holds no gateway lock, so it can't
        // deliver the notification itself). `None` when no notifier is wired.
        let delegation_tx = self.delegation_tx.clone();
        let pump_vendor = session.vendor;
        let pump_host = session.host.clone();
        let heartbeat_interval = self.turn_heartbeat_interval;
        let handle = tokio::spawn(async move {
            use std::time::Instant;
            // V0.8.4 P1: split the event stream into ANSWER (new message)
            // and PROGRESS (one live, edited status message per turn).
            let progress_on = progress_enabled();
            let throttle = progress_throttle();
            // The session's INBOUND attachment. Deliberately re-acquired, not
            // snapshotted once: `events()` attaches to the transport that
            // carries the session NOW (see `HarnessAdapter::events`), and the
            // state machine below rebuilds it whenever a stream ends.
            let attachment = session.adapter.event_attachment();
            let mut events = session.adapter.events(&session.thread);
            let digest = project_dir
                .as_ref()
                .and_then(|dir| patele_harness::execution::turns_mirror::digest(dir, &session_id))
                .unwrap_or_default();
            let mut seq: u64 = digest.max_answer_seq;
            // boundary re-read accounts for a row already appended
            let mut vendor_turn: u64 = digest.user_turns.saturating_sub(1);
            let mut epoch: u64 = 0; // status epoch → one per turn
                                    // Step ids must stay unique across pump lives (`epoch` and the
                                    // adapters' item ids both restart), since `steps.jsonl` outlives
                                    // them: one nonce per pump.
            let step_nonce = format!(
                "{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            // The current turn's step inputs by item id (a completion may not
            // repeat its call's input) and the steps already recorded.
            let mut step_turn: u64 = 0;
            let mut step_inputs: HashMap<String, String> = HashMap::new();
            let mut steps_recorded: HashMap<String, usize> = HashMap::new();
            let mut fold = crate::progress::ProgressFold::new();
            let mut dirty = false;
            let mut last_emit: Option<Instant> = None;
            let mut last_sent: Option<String> = None;
            // v0.9 T5 — baseline activity_events at the start of each turn
            // (approximation for signals.tool_calls).
            let mut activity_at_turn_start: Option<u64> = None;
            // v0.9.5 feedback fix — delegation notifications fire on the VENDOR
            // TURN boundary, not per mirrored assistant message (legacy harness narrates
            // checkpoints as separate messages inside one turn; per-message
            // notification floods the parent's context). Track, within the
            // current vendor turn: the latest mirrored (turn_id, text) — the
            // boundary's final answer — plus every mirrored turn id (batch
            // dedup bookkeeping) and the interim count.
            let mut turn_last_answer: Option<(String, String)> = None;
            // Every text row the open turn has written, in order — its answer
            // when it closes (a long turn is written in pieces, #209).
            let mut turn_said: Vec<String> = Vec::new();
            let mut turn_covered: Vec<String> = Vec::new();
            let mut turn_notes: usize = 0;
            // Assistant messages a turn-bounded protocol produced that are
            // still waiting for the turn's boundary, and when the oldest of
            // them started waiting. The wait buys ONE thing — the boundary
            // knows which message is the turn's LAST, so that row carries the
            // turn's status/usage/conclusion — and `held_since` is what keeps
            // it from being paid for with unbounded silence (GitHub #206).
            let mut pending_answers: Vec<String> = Vec::new();
            let mut held_since: Option<Instant> = None;
            // This turn already handed the chat text ahead of its boundary, so
            // the boundary owes the closing status line instead of an answer.
            let mut released_mid_turn = false;
            let mut turn_last_context_pct: Option<u64> = None;
            // Immediate-flush protocols can deliver one or more assistant
            // messages before their terminal boundary arrives. Remember that
            // the current vendor turn already produced visible text so an
            // otherwise-empty TurnCompleted does not create a duplicate web
            // status-only Answer.
            let mut turn_had_answer = false;
            // The final text + the reply target used by its ordinary web
            // Answer. Held independently from delegation bookkeeping so an
            // IM mirror never depends on the turns.jsonl append succeeding.
            let mut mirror_last_answer: Option<(String, ChatKey)> = None;
            // v0.8.x (concurrency review §4.1 P2) — the turn-timeout watchdog,
            // folded from a detached per-turn `tokio::spawn` into THIS
            // per-session pump's own `tokio::select!` loop (one fewer task per
            // turn; the pump already lives for the session's whole lifetime).
            // `watch_timeout == 0` disables it entirely (matches the pre-fold
            // early return). The `events.next()` branch is gated on `streaming`
            // (a `select!` guard, not a `break`) so the loop never hot-spins on
            // an exhausted stream, while the watchdog keeps ticking (mirrors the
            // pre-fold design, where the watchdog task was fully independent
            // of the pump's own stream lifecycle — a dead/hung child still
            // gets the heads-up).
            let watch_timeout = gateway_turn_timeout_duration();
            let watch_poll = watch_timeout.min(std::time::Duration::from_secs(10));
            // ---- inbound attachment state (2026-08-09) ----
            // `events` holds a pollable stream.
            let mut streaming = true;
            // No further attachment is possible (a one-shot stream that ended).
            let mut closed = false;
            // Set the moment a vendor stream ends and cleared by the first
            // event that proves a rebuilt attachment: `(detached_at, attempts)`.
            // While it is `Some` the session is BLIND, and an `Error` arriving
            // on the unproven stream is an attach diagnostic (a failed re-dial),
            // not a turn outcome.
            let mut detached: Option<(Instant, u32)> = None;
            // `events` holds the synthetic detach report rather than a vendor
            // attachment — its end must not be read as a second detach.
            let mut reporting = false;
            let mut watch_tracked_turn: Option<String> = None;
            let mut watch_idle = std::time::Duration::ZERO;
            let mut watch_last_activity: u64 = 0;
            let mut watch_warned_turn: Option<String> = None;
            // Item ids of in-flight tool/command work. A long silent tool
            // (build, test suite, MCP call) legitimately emits no further
            // events while it runs — that is NOT a stall. Cleared on item
            // complete and at turn boundary so a lost complete cannot
            // suppress the watchdog forever.
            let mut open_work_items: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            // The mid-turn liveness heartbeat's own bookkeeping: which turn is
            // open (paneless protocols only) and when its last durable busy row
            // was written. `None` turn = no window open, so nothing to refresh.
            let mut heartbeat_turn: Option<(String, Instant)> = None;
            let mut heartbeat_last: Option<Instant> = None;
            let mut structured_turn_open = false;
            // The ADAPTER's execution-turn id currently in flight. `Error`
            // events carry no id of their own, so the open turn is what they
            // end; a delegation request bound to it resolves on that boundary.
            let mut open_exec_turn: Option<String> = None;
            // The last execution turn this pump SAW, open or already ended.
            // Unlike `open_exec_turn` it survives the boundary, because the
            // turn a vendor opens to continue its own work arrives after it
            // and has to name what it is continuing (GitHub #198/#199).
            let mut last_exec_turn: Option<String> = None;
            // What the OPEN turn continues, for the durable chain edge on its
            // transcript rows. Cleared with `open_exec_turn`, so a turn patele
            // asked for never inherits the previous one's edge.
            let mut open_continues_from: Option<String> = None;
            // Completed vendor turns, for the ordinal a completion report
            // shows. Counted from EXECUTION boundaries, never from accepted
            // inputs: `turn 2` used to name the second message delivered while
            // carrying the first turn's answer (issue #201, R6).
            let mut completed_turns: u64 = 0;

            loop {
                // Flush timer, armed only while a throttled update waits.
                let flush = async {
                    if let Some(t) = last_emit {
                        let deadline = t + throttle;
                        let now = Instant::now();
                        if now < deadline {
                            tokio::time::sleep(deadline - now).await;
                        }
                    }
                };
                // Watchdog tick, armed only while the window is enabled — a
                // fresh timer each loop iteration (same shape as `flush`), so
                // it naturally restarts on every event this select! observes
                // (`biased` events.next()/flush always win a simultaneous
                // wakeup), giving idle timing that starts from the true last
                // activity rather than a fixed independent cadence.
                let watchdog_tick = async {
                    if watch_timeout.is_zero() {
                        std::future::pending::<()>().await;
                    } else {
                        tokio::time::sleep(watch_poll).await;
                    }
                };
                // Re-attach timer, armed only while the session is detached and
                // a rebuild is still possible. Backoff is per attempt so a
                // vendor that is genuinely down is retried at a 60s floor
                // forever rather than given up on: the session outlives any one
                // transport, so the pump keeps offering to re-attach for as
                // long as the session is live.
                let reattach_tick = async {
                    match detached {
                        Some((_, attempts)) if !streaming && !closed => {
                            tokio::time::sleep(reattach_backoff(attempts)).await;
                        }
                        _ => std::future::pending::<()>().await,
                    }
                };

                // Held-text release timer, armed only while a structured turn
                // holds something it has said. The hold may delay a message by
                // one heartbeat, never longer: waiting for the NEXT vendor event
                // to notice the deadline left a line said just before a silent
                // twenty-minute tool call unsent until the tool returned (#209).
                let hold_deadline = held_since
                    .filter(|_| structured_turn_open && !pending_answers.is_empty())
                    .map(|held| held + heartbeat_interval);

                tokio::select! {
                    biased;
                    wake = next_pump_wake(&mut events, hold_deadline), if streaming => {
                        // A due hold enters the SAME delivery path a vendor
                        // event does, as an inert marker that skips everything
                        // a vendor event means (liveness, heartbeat rows,
                        // accounting): the clock ran out, the vendor did
                        // nothing.
                        let (maybe, vendor_event) = match wake {
                            PumpWake::Vendor(maybe) => (maybe, true),
                            PumpWake::HoldDue => (Some(hold_due_marker()), false),
                        };
                        let Some(evt) = maybe else {
                            streaming = false;
                            if reporting {
                                // The synthetic detach report drained; the
                                // re-attach schedule below owns what happens next.
                                reporting = false;
                                continue;
                            }
                            if attachment == EventAttachment::OneShot {
                                // Nothing to rebuild (terminal protocol tails a
                                // transcript from a cursor; a second tail loop
                                // would double every answer). Keep the watchdog
                                // ticking, exactly as before.
                                closed = true;
                                if watch_timeout.is_zero() {
                                    break;
                                }
                                continue;
                            }
                            // A vendor stream ended. That is an ATTACHMENT fact,
                            // never a session fact — the sid is still live and
                            // the write path (resume-by-sid / re-dial) already
                            // rebuilds itself. Record the blind window, tell the
                            // truth about any turn it swallowed, and rebuild.
                            if detached.is_none() {
                                detached = Some((Instant::now(), 0));
                                if let Some(ppath) = progress_path.as_ref() {
                                    let ev = patele_core::progress::build_session_stream_detached_event(
                                        &session.role,
                                        &session_id,
                                        &session.project,
                                        "stream_ended",
                                    );
                                    if let Err(err) =
                                        patele_core::progress::append_event(ppath, &ev)
                                    {
                                        tracing::warn!(
                                            session = %session_id,
                                            error = %err,
                                            "pump: failed to record session_stream_detached"
                                        );
                                    }
                                }
                                tracing::warn!(
                                    session = %session_id,
                                    vendor = ?pump_vendor,
                                    "pump: inbound event stream detached — re-attaching"
                                );
                                // A turn that was in flight died with the
                                // transport carrying it: whatever completion it
                                // had is on the far side of a connection that no
                                // longer exists. Feed the loss through the SAME
                                // path a vendor-reported failure takes (one
                                // terminal ledger row, one turns.jsonl `failed`
                                // record, one parent notification, one IM
                                // message) instead of leaving the session
                                // "working" forever.
                                let open_turn = session
                                    .turn_started_at
                                    .lock()
                                    .map(|g| g.is_some())
                                    .unwrap_or(false);
                                if open_turn {
                                    let turn_id = session
                                        .watched_turn
                                        .lock()
                                        .ok()
                                        .and_then(|g| g.as_ref().map(|(id, _)| id.clone()))
                                        .or_else(|| {
                                            heartbeat_turn.as_ref().map(|(id, _)| id.clone())
                                        })
                                        .unwrap_or_default();
                                    events = Box::pin(futures::stream::once(async move {
                                        ThreadEvent::Error(patele_harness::ThreadErrorEvent {
                                            kind: "stream_detached".to_string(),
                                            message: detached_turn_message(&turn_id),
                                        })
                                    }));
                                    reporting = true;
                                    streaming = true;
                                }
                            }
                            continue;
                        };
                        if vendor_event {
                        // First event on a rebuilt attachment — but only a
                        // non-`Error` one proves it. A failed re-dial surfaces as
                        // a single `Error` followed by the stream ending again,
                        // so forwarding it would put one message per retry in
                        // the chat. Nothing is lost by holding it back: if a
                        // turn was open, the detach above ALREADY reported and
                        // closed it, and if none was, a connect diagnostic is
                        // not a turn boundary. An adapter's own in-flight-loss
                        // signal arrives on the PROVEN attachment (before its
                        // stream ends), so it is never the event suppressed here.
                        if detached.is_some() && !reporting {
                            if let ThreadEvent::Error(err) = &evt {
                                tracing::warn!(
                                    session = %session_id,
                                    kind = %err.kind,
                                    error = %err.message,
                                    "pump: re-attach attempt failed"
                                );
                                continue;
                            }
                            if let Some((since, attempts)) = detached.take() {
                                let gap_ms = since.elapsed().as_millis() as u64;
                                if let Some(ppath) = progress_path.as_ref() {
                                    let ev = patele_core::progress::build_session_stream_reattached_event(
                                        &session.role,
                                        &session_id,
                                        &session.project,
                                        gap_ms,
                                        attempts,
                                    );
                                    if let Err(err) =
                                        patele_core::progress::append_event(ppath, &ev)
                                    {
                                        tracing::warn!(
                                            session = %session_id,
                                            error = %err,
                                            "pump: failed to record session_stream_reattached"
                                        );
                                    }
                                }
                                tracing::info!(
                                    session = %session_id,
                                    gap_ms,
                                    attempts,
                                    "pump: inbound event stream re-attached"
                                );
                            }
                        }
                        // Liveness tick: ANY event (assistant delta, tool-use,
                        // progress, turn-completed) means the turn is doing work,
                        // so the turn-timeout watchdog resets its idle clock. Only
                        // TRUE silence (no event for the whole idle window) is a
                        // stall. Counts every event, before any branch/filter.
                        session.activity_events.fetch_add(1, Ordering::SeqCst);
                        // Track open tool/command work so a long silent tool
                        // run does not look like a hung turn.
                        track_open_work_items(&mut open_work_items, &evt);
                        // v0.8.19 `/status` — record the wall-clock of this event
                        // right beside the liveness counter. `/status` derives the
                        // 🔴 stuck state from it the SAME way the watchdog does (a
                        // turn in flight whose last event is older than the idle
                        // window = silent = STUCK).
                        if let Ok(mut last) = session.last_event_at.lock() {
                            *last = Some(Instant::now());
                        }
                        // A queued adapter submission starts only after its
                        // predecessor completes. The submit call cannot stamp
                        // that future boundary, so canonical TurnStarted is the
                        // authority that opens a fresh working window when the
                        // previous TurnCompleted already cleared it. Native
                        // same-turn Inject emits no second TurnStarted and thus
                        // preserves the original elapsed time.
                        if let ThreadEvent::TurnStarted { turn_id, opening } = &evt {
                            // An internal line parked behind the turn that just
                            // ended is the question now: its answer takes the
                            // route it was submitted with, from here and not
                            // before (#242).
                            open_turn_route(&session, turn_id);
                            structured_turn_open = true;
                            // What an earlier stretch said outside any turn is
                            // not this turn's answer.
                            turn_said.clear();
                            // The execution turn a delegation request is bound
                            // to. Recording it here is what lets a boundary
                            // resolve exactly the requests that asked for THIS
                            // turn, and what turns "written to the harness"
                            // into the stronger "observed executing" (#201).
                            open_exec_turn = Some(turn_id.clone());
                            // A turn the VENDOR opened carries on the previous
                            // one's work, so that turn's outstanding requests
                            // move onto this one. `last_exec_turn` outlives the
                            // boundary precisely for this: `open_exec_turn` is
                            // cleared when a turn ends, and the continuation
                            // arrives afterwards (GitHub #198/#199).
                            let continues_from = match opening {
                                patele_harness::TurnOpening::VendorContinuation => {
                                    last_exec_turn.clone()
                                }
                                patele_harness::TurnOpening::Submitted => None,
                            };
                            last_exec_turn = Some(turn_id.clone());
                            open_continues_from = continues_from.clone();
                            if let Some(dtx) = delegation_tx.as_ref() {
                                let _ = dtx.send(
                                    crate::delegation::DelegationPulse::TurnOpened {
                                        child_sid: session_id.clone(),
                                        exec_turn_id: turn_id.clone(),
                                        continues_from,
                                    },
                                );
                            }
                            if let Ok(mut started) = session.turn_started_at.lock() {
                                if started.is_none() {
                                    *started = Some(Instant::now());
                                }
                            }
                            // …and the silence watchdog follows the same
                            // authority. The submit path arms only the turns it
                            // knows are running (`Started` / `Injected`), so a
                            // turn that was QUEUED behind a predecessor is armed
                            // here, the moment it actually begins — with a fresh
                            // `visible_events` baseline. Re-arming on a
                            // different id also drops a stale arm left by a turn
                            // that already answered but whose tick has not run
                            // yet; without that, every queued turn would go
                            // unwatched.
                            if !watch_timeout.is_zero() {
                                if let Ok(mut watch) = session.watched_turn.lock() {
                                    let stale = watch
                                        .as_ref()
                                        .map(|(armed, _)| armed != turn_id)
                                        .unwrap_or(true);
                                    if stale {
                                        *watch = Some((
                                            turn_id.clone(),
                                            session.visible_events.load(Ordering::SeqCst),
                                        ));
                                    }
                                }
                            }
                        }
                        // 👀 ack clear: the FIRST event of a turn is the moment
                        // the silent gap ends (💭 thinking / first progress), so
                        // remove the ack reaction added at dispatch. TAKE the
                        // pending msg_id (→ None) so this fires exactly once per
                        // turn; route the clear to the session's CURRENT reply
                        // target (the same reply_to→owner the answer below uses),
                        // so a turn driven from Telegram clears on Telegram.
                        // Fire-and-forget: the daemon egress swallows failures.
                        let pending_ack = session
                            .pending_reaction
                            .lock()
                            .ok()
                            .and_then(|mut p| p.take());
                        if let Some(ack_msg_id) = pending_ack {
                            let ack_target = pump_target(&session);
                            if !tx.send(GatewayEvent {
                                interim: false,
                                id: format!("gateway-reaction-clear-{session_id}-{ack_msg_id}"),
                                channel: ack_target.channel.clone(),
                                chat_id: ack_target.chat_id.clone(),
                                thread_ts: ack_target.thread.clone(),
                                content: String::new(),
                                kind: GatewayEventKind::Reaction {
                                    message_id: ack_msg_id,
                                    on: false,
                                },
                                attachments: Vec::new(),
                                options: Vec::new(),
                                status: None,
                                sid: Some(session_id.clone()),
                                slug: Some(session.project.clone()),
                            }) {
                                break;
                            }
                        }
                        // v0.9 T5 — track activity baseline while a turn is in
                        // flight (for experience signals.tool_calls). Snapshot
                        // on the first event after turn_started_at becomes Some.
                        {
                            let in_flight = session
                                .turn_started_at
                                .lock()
                                .map(|g| g.is_some())
                                .unwrap_or(false);
                            if in_flight && activity_at_turn_start.is_none() {
                                // activity_events already includes this event.
                                activity_at_turn_start = Some(
                                    session
                                        .activity_events
                                        .load(Ordering::SeqCst)
                                        .saturating_sub(1),
                                );
                            }
                        }
                        // The paneless turn-liveness mirror. A terminal session
                        // gets mid-turn progress rows from its hooks; stream-json
                        // and ACP have none, so the pump used to mirror only the
                        // turn's END — and every reader that classifies activity
                        // from the FILE (MCP `agent_read`/`agent_read`,
                        // web, CLI) saw a hard-working session as `idle`, or as
                        // `stale` once the submit row aged past the 5-minute warn
                        // window. Keyed on `is_terminal()` rather than on a
                        // vendor, so a new paneless harness inherits it.
                        if !session.protocol.is_terminal() {
                            match &evt {
                                ThreadEvent::TurnStarted { turn_id, .. } => {
                                    // A structured turn start is the first
                                    // authoritative proof that work is underway.
                                    // Persist it immediately: capacity eviction
                                    // ranks by meta.last_active, so waiting until
                                    // a long turn ends can misclassify an
                                    // actively working child as oldest.
                                    if let Some(dir) = project_dir.as_ref() {
                                        refresh_session_activity_meta(
                                            dir,
                                            &session.project,
                                            &session_id,
                                            session.vendor,
                                            progress_projection.as_deref(),
                                            &session_catalog,
                                        );
                                    }
                                    let now = Instant::now();
                                    heartbeat_turn = Some((turn_id.clone(), now));
                                    heartbeat_last = Some(now);
                                }
                                // A terminal boundary closes the window. The
                                // `chat_turn_completed` row appended below is the
                                // idle tail; a heartbeat landing after it would
                                // pin the session to `working` forever.
                                ThreadEvent::TurnCompleted { .. }
                                | ThreadEvent::TurnFailed { .. }
                                | ThreadEvent::Error(_) => {
                                    heartbeat_turn = None;
                                    heartbeat_last = None;
                                }
                                // Anything else inside an open turn is real work
                                // (tool step, assistant chunk). Refresh the sid's
                                // tail timestamp so the classifier keeps reading
                                // `working` — throttled, because this is the hot
                                // path and the row only has to beat the warn
                                // window, not track every token.
                                _ => {
                                    if let (Some((turn_id, started)), Some(ppath)) =
                                        (heartbeat_turn.as_ref(), progress_path.as_ref())
                                    {
                                        let now = Instant::now();
                                        let due = heartbeat_last.is_none_or(|last| {
                                            now.duration_since(last) >= heartbeat_interval
                                        });
                                        if due {
                                            heartbeat_last = Some(now);
                                            let ev = patele_core::progress::build_chat_turn_running_long_event(
                                                &session.role,
                                                &session_id,
                                                &session.project,
                                                turn_id,
                                                now.duration_since(*started).as_secs(),
                                            );
                                            if let Err(err) =
                                                patele_core::progress::append_event(ppath, &ev)
                                            {
                                                tracing::warn!(
                                                    session = %session_id,
                                                    error = %err,
                                                    "paneless pump: failed to mirror chat_turn_running_long"
                                                );
                                            }
                                            // Keep the persisted activity stamp in
                                            // step with the heartbeat: a long turn
                                            // must not read as the least-recently
                                            // active session to capacity eviction.
                                            if let Some(dir) = project_dir.as_ref() {
                                                refresh_session_activity_meta(
                                                    dir,
                                                    &session.project,
                                                    &session_id,
                                                    session.vendor,
                                                    progress_projection.as_deref(),
                                                    &session_catalog,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // v0.8.19 `/status` — a terminal turn ends the in-flight
                        // window: clear `turn_started_at` (→ 🟢 idle) and the
                        // activity summary. Protocol-INDEPENDENT (both tmux and
                        // stream-json adapters emit `TurnCompleted`), unlike the
                        // stream-json-only progress mirror just below. Mirrors the
                        // submit path's set, on the same shared cell.
                        //
                        // v0.9 T5 — BEFORE clearing, capture duration + signals
                        // and append one kind:turn experience record (derived
                        // index; failure never breaks the pump).
                        if let Some((turn_id, usage, model)) = turn_terminal_accounting(&evt) {
                            let duration_ms = session
                                .turn_started_at
                                .lock()
                                .ok()
                                .and_then(|g| *g)
                                .map(|start| start.elapsed().as_millis() as u64);
                            let steered = session
                                .steered_this_turn
                                .swap(false, Ordering::SeqCst);
                            let activity_now =
                                session.activity_events.load(Ordering::SeqCst);
                            let tool_calls = activity_now.saturating_sub(
                                activity_at_turn_start.unwrap_or(activity_now),
                            );
                            activity_at_turn_start = None;

                            if let Ok(mut started) = session.turn_started_at.lock() {
                                *started = None;
                            }
                            if let Ok(mut act) = session.latest_activity.lock() {
                                *act = None;
                            }

                            if let Some(dir) = project_dir.as_ref() {
                                let model_owned = model
                                    .filter(|model| !model.is_empty())
                                    .map(str::to_string);
                                let cost_usd = {
                                    let m = model_owned.as_deref().unwrap_or("");
                                    patele_cost::resolve_turn_cost(
                                        usage,
                                        session.vendor.cost_vendor(),
                                        m,
                                    )
                                };
                                // Prefer the adapter turn_id (joins chat_turn_completed);
                                // synthesize `{sid}-{seq+1}` when empty (matches the
                                // upcoming ANSWER-side turns writer id shape).
                                let exp_turn_id = if turn_id.is_empty() {
                                    format!("{session_id}-{}", seq.saturating_add(1))
                                } else {
                                    turn_id.to_string()
                                };
                                let usage_opt = if usage.total() == 0
                                    && usage.reported_cost_usd.is_none()
                                    && model_owned.is_none()
                                {
                                    None
                                } else {
                                    Some(*usage)
                                };
                                let record = patele_harness::execution::experience::ExperienceRecord::Turn(
                                    patele_harness::execution::experience::TurnExperience {
                                        sid: session_id.clone(),
                                        turn_id: exp_turn_id,
                                        ts: chrono::Utc::now(),
                                        vendor: vendor_str(session.vendor).to_string(),
                                        model: model_owned,
                                        role: session.role.clone(),
                                        usage: usage_opt,
                                        cost_usd,
                                        duration_ms,
                                        role_sha: pump_role_sha.clone(),
                                        skills_sha: pump_skills_sha.clone(),
                                        signals: patele_harness::execution::experience::TurnSignals {
                                            tool_calls,
                                            steered,
                                            error_recovered: None,
                                        },
                                    },
                                );
                                if let Err(err) = patele_harness::execution::experience::append_experience(
                                    dir, &record,
                                ) {
                                    tracing::warn!(
                                        session = %session_id,
                                        error = %err,
                                        "patele-im: failed to append experience.jsonl"
                                    );
                                }
                            }
                        }
                        // A canonical failure is a terminal turn boundary too.
                        // Leaving the submit-side marker set makes inline waits
                        // time out and reports the failed session as still
                        // working even though every adapter has ended the turn.
                        if matches!(
                            &evt,
                            ThreadEvent::TurnFailed { .. } | ThreadEvent::Error(_)
                        ) {
                            activity_at_turn_start = None;
                            session.steered_this_turn.store(false, Ordering::SeqCst);
                            if let Ok(mut started) = session.turn_started_at.lock() {
                                *started = None;
                            }
                            if let Ok(mut act) = session.latest_activity.lock() {
                                *act = None;
                            }
                            // …and the SAME boundary has to reach the file, or
                            // the durable truth outlives the in-memory one and a
                            // dead session reads as forever-`working` to every
                            // parent polling it. `TurnFailed` already lands a row
                            // through the shared terminal accounting below;
                            // `Error` is the third boundary and carries no
                            // accounting at all, so it is absent from that
                            // projection and needs its own close here. Zero usage
                            // and no model → it contributes nothing to the ledger;
                            // its only job is to end the busy window. Paneless
                            // only: a terminal session's Stop hook closes its own.
                            if !session.protocol.is_terminal() {
                                if let (ThreadEvent::Error(_), Some(ppath)) =
                                    (&evt, progress_path.as_ref())
                                {
                                    let ev =
                                        patele_core::progress::build_chat_turn_completed_event(
                                            &session.role,
                                            &session_id,
                                            "",
                                            &patele_harness::UnifiedTokenUsage::default(),
                                            None,
                                        );
                                    if let Err(err) =
                                        patele_core::progress::append_event(ppath, &ev)
                                    {
                                        tracing::warn!(
                                            session = %session_id,
                                            error = %err,
                                            "paneless pump: failed to close the busy window on Error"
                                        );
                                    }
                                }
                            }
                        }
                        // v0.8.11 E4 — for a paneless session (no hooks:
                        // stream-json AND acp), the pump mirrors each terminal
                        // turn's accounting to progress.jsonl with the sid, so the
                        // session-list activity classifier (which keys off the
                        // latest sid-tagged event) sees it as active and
                        // `last_activity_seconds` tracks — and the per-session
                        // cost/token accounting has its `usage` row for EVERY
                        // vendor (v0.9.5 feedback: legacy harness/acp/pi/pi
                        // sessions previously never accrued a ledger row on the
                        // acp path). Tmux sessions get this from their Stop
                        // hook → gate on protocol to avoid a double-write.
                        if !session.protocol.is_terminal() {
                            if let (
                                Some((turn_id, usage, model)),
                                Some(ppath),
                            ) = (turn_terminal_accounting(&evt), progress_path.as_ref())
                            {
                                let ev = patele_core::progress::build_chat_turn_completed_event(
                                    &session.role,
                                    &session_id,
                                    turn_id,
                                    usage,
                                    model,
                                );
                                if let Err(err) =
                                    patele_core::progress::append_event(ppath, &ev)
                                {
                                    tracing::warn!(
                                        session = %session_id,
                                        error = %err,
                                        "stream-json pump: failed to mirror chat_turn_completed"
                                    );
                                }
                                // …and when the vendor still holds work that
                                // will wake its own model, say so AFTER that
                                // row. `chat_turn_completed` is an idle tail to
                                // the activity classifier, so a child three
                                // turns into one dispatched task would read
                                // `idle` to every parent polling it while it
                                // was hard at work (GitHub #198). Deliberately
                                // one row per boundary and not a heartbeat: a
                                // session that goes genuinely silent still ages
                                // into `stale` rather than being pinned to
                                // `working` forever.
                                if !turn_boundary_continuation(&evt).is_settled() {
                                    let ev =
                                        patele_core::progress::build_chat_turn_continues_event(
                                            &session.role,
                                            &session_id,
                                            &session.project,
                                            turn_id,
                                        );
                                    if let Err(err) =
                                        patele_core::progress::append_event(ppath, &ev)
                                    {
                                        tracing::warn!(
                                            session = %session_id,
                                            error = %err,
                                            "stream-json pump: failed to mirror chat_turn_continues"
                                        );
                                    }
                                }
                                // Fold the row just appended into meta.json NOW.
                                // The other refresh rides the ANSWER mirror, which
                                // precedes this event — so a one-turn session has
                                // no later answer to piggyback on, and its
                                // cost/tokens/observed_model stayed blank forever
                                // (the team view's empty 模型/成本 columns for
                                // every quick probe).
                                if let Some(dir) = project_dir.as_ref() {
                                    refresh_session_activity_meta(
                                        dir,
                                        &session.project,
                                        &session_id,
                                        session.vendor,
                                        progress_projection.as_deref(),
                                        &session_catalog,
                                    );
                                }
                            }
                        }
                        }
                        // What the turn's boundary may name as its conclusion
                        // when the vendor names none: the last message of a
                        // folded batch (see `fold_held`).
                        let mut held_last: Option<String> = None;
                        let mut answer_texts = match &evt {
                            ThreadEvent::ItemCompleted { item } => match &item.details {
                                // A message of nothing but whitespace says
                                // nothing: never a blank chat message or row.
                                ThreadItemDetails::AgentMessage(text) if !text.trim().is_empty() => {
                                    if session.protocol.is_terminal() || !structured_turn_open {
                                        vec![text.clone()]
                                    } else {
                                        if pending_answers.is_empty() {
                                            held_since = Some(Instant::now());
                                        }
                                        pending_answers.push(text.clone());
                                        Vec::new()
                                    }
                                }
                                _ => Vec::new(),
                            },
                            ThreadEvent::TurnCompleted { .. } => {
                                let (text, last) = fold_held(std::mem::take(&mut pending_answers));
                                held_last = last;
                                text.into_iter().collect()
                            }
                            // What the turn said before it failed is still
                            // what it said — output that was produced and paid
                            // for. It goes out as an ordinary message AHEAD of
                            // the failure instead of being discarded with it.
                            ThreadEvent::TurnFailed { err, .. } | ThreadEvent::Error(err) => {
                                let (text, _) = fold_held(std::mem::take(&mut pending_answers));
                                text.into_iter()
                                    .chain(std::iter::once(err.message.clone()))
                                    .collect()
                            }
                            _ => Vec::new(),
                        };
                        // A turn boundary is an accounting fact, never a
                        // DELIVERY schedule. Waiting for one is what left a
                        // chat in total silence for 11.7 hours while its
                        // session answered in 57 seconds: the answer sat in
                        // `pending_answers` because a Stop hook kept refusing
                        // to end the turn (GitHub #206). Release what is held
                        // the moment waiting can no longer buy the status
                        // stamp cheaply:
                        //   - the chat is WAITING ON THIS TURN — a message the
                        //     vendor absorbed mid-turn is being answered by it,
                        //     so its text is a reply to a human, not narration;
                        //   - or the hold has outlived one liveness heartbeat,
                        //     the same window that says a working turn may not
                        //     go silent to the outside longer than that —
                        //     noticed by the next vendor event or, when the
                        //     vendor is silent, by the hold timer itself.
                        // What is released goes out FOLDED into one message:
                        // a working session narrates in short lines, and a
                        // chat that gets one message per heartbeat can follow
                        // it without being buzzed once per line.
                        // Cost of releasing: this turn's rows carry no status
                        // (`is_final_answer` needs the boundary), so the
                        // boundary pays it back as a closing status line.
                        if answer_texts.is_empty()
                            && !pending_answers.is_empty()
                            && (!vendor_event
                                || session.steered_this_turn.load(Ordering::SeqCst)
                                || held_since
                                    .is_some_and(|held| held.elapsed() >= heartbeat_interval))
                        {
                            let (text, _) = fold_held(std::mem::take(&mut pending_answers));
                            answer_texts = text.into_iter().collect();
                            released_mid_turn = true;
                        }
                        if pending_answers.is_empty() {
                            held_since = None;
                        }
                        let is_turn_boundary = matches!(
                            &evt,
                            ThreadEvent::TurnCompleted { .. }
                                | ThreadEvent::TurnFailed { .. }
                                | ThreadEvent::Error(_)
                        );
                        if is_turn_boundary {
                            // The ordinal of the turn that just ENDED. It used
                            // to count accepted user rows, so a child that had
                            // three messages delivered but had finished one
                            // reported its first answer as "turn 3" — and a
                            // parent reading `turn 2` on the header of turn 1's
                            // answer trusted the wrong number (issue #201, R6).
                            // A durable row carries a `status` only on the
                            // FINAL answer of its turn, so counting those is
                            // the same "completed turns" fact, recovered across
                            // a restart. This turn's own row is not written
                            // yet, hence `fallback = previous + 1`.
                            // The durable count covers every PREVIOUS turn
                            // (this one's row is appended below), and it is
                            // what carries the ordinal across a resume — a
                            // fresh pump starts counting at zero. Whichever of
                            // the two is larger is how many turns finished
                            // before this one; this one is the next.
                            let durable = project_dir
                                .as_ref()
                                .and_then(|dir| {
                                    patele_harness::execution::turns_mirror::digest(
                                        dir,
                                        &session_id,
                                    )
                                })
                                .map(|digest| digest.status_turns)
                                .unwrap_or(completed_turns);
                            completed_turns = durable.max(completed_turns).saturating_add(1);
                            vendor_turn = completed_turns;
                        }
                        if !answer_texts.is_empty() {
                            turn_had_answer = true;
                        }
                        if is_turn_boundary && answer_texts.is_empty() {
                            // The turn has ended visibly even though no answer
                            // rides its boundary: disarm the stall watchdog here,
                            // or a turn whose every line went out mid-turn is
                            // reported silent — and STUCK — minutes after it
                            // finished.
                            session.visible_events.fetch_add(1, Ordering::SeqCst);
                            // The boundary closes the turn's last progress card
                            // even when no answer rides it — otherwise the card
                            // stays open, and the NEXT turn's steps edit it.
                            if progress_on && fold.has_activity() && !fold.done() {
                                fold.mark_done();
                                if !flush_progress(
                                    &tx, &session, &session_id, epoch, &fold,
                                    &mut last_sent, &mut last_emit, &mut dirty,
                                ) {
                                    break;
                                }
                                epoch = epoch.saturating_add(1);
                            }
                            fold = crate::progress::ProgressFold::new();
                            dirty = false;
                            last_emit = None;
                            last_sent = None;
                            let live_status = resolved_thread_status(
                                Arc::clone(&session.adapter),
                                session.thread.clone(),
                                &session_id,
                            )
                            .await;
                            let meta_status = session_catalog.get(&session_id).map(|entry| entry.meta);
                            let projected = progress_projection.as_ref().and_then(|projection| {
                                projection.session_snapshot(&session.project, &session_id)
                            });
                            let current_usage = turn_terminal_accounting(&evt).map(|(_, usage, _)| *usage);
                            let status = patele_harness::TurnStatus {
                                model: live_status.model.clone().or_else(|| {
                                    projected.as_ref().and_then(|snapshot| snapshot.observed_model.clone())
                                }).or_else(|| meta_status.as_ref().and_then(|meta| {
                                    meta.observed_model.clone().or_else(|| meta.model.clone())
                                })),
                                context: live_status.context,
                                turn: vendor_turn,
                                cost_usd: projected.as_ref().and_then(|snapshot| snapshot.pricing(session.vendor).cost_usd).or_else(|| {
                                    let base = meta_status.as_ref().and_then(|meta| meta.cost_usd);
                                    current_usage.and_then(|usage| patele_cost::resolve_turn_cost(
                                        &usage,
                                        session.vendor.cost_vendor(),
                                        live_status.model.as_deref().unwrap_or(""),
                                    ).map(|cost| base.unwrap_or(0.0) + cost)).or(base)
                                }),
                                tokens_total: projected.as_ref().and_then(|snapshot| snapshot.tokens_total).or_else(|| {
                                    let base = meta_status.as_ref().and_then(|meta| meta.tokens_total);
                                    current_usage.map(|usage| base.unwrap_or(0).saturating_add(usage.total())).or(base)
                                }),
                            };
                            turn_last_context_pct =
                                crate::delegation::context_pct(Some(&status));
                            let chat_key = pump_target(&session);
                            // A turn whose text went out mid-turn (GitHub #206)
                            // still owes the chat its CLOSING receipt: the
                            // status line an in-boundary answer carries along.
                            // Without it a chat that has been reading live
                            // narration for hours never learns the turn ended,
                            // and never sees the turn's model / ctx / cost.
                            // Text surface only — the web console renders the
                            // same facts from the status frame's own fields —
                            // and only for someone who is actually addressed
                            // here, the same rule the answer path applies.
                            let has_addressee = chat_key.channel == "web"
                                || current_session.is_focused(&chat_key, &session_id)
                                || latest_turn_origin(&session) == TurnOrigin::User;
                            let closing_line = (released_mid_turn
                                && chat_key.channel != "web"
                                && has_addressee)
                                .then(|| {
                                    patele_harness::render_status_line(
                                        &patele_harness::StatusIdentity {
                                            slug: &session.project,
                                            sid: &session_id,
                                            vendor: vendor_str(session.vendor),
                                            role: &session.role,
                                            title: meta_status
                                                .as_ref()
                                                .and_then(|meta| meta.title.as_deref()),
                                        },
                                        &status,
                                    )
                                });
                            // The durable half of the same receipt: every row this
                            // turn wrote went out mid-turn without a status, so
                            // without a closing row nothing on disk says the turn
                            // ended — a reload showed no footer, and the completed
                            // turn count (status-bearing rows) came up short.
                            // Empty `assistant`: it says nothing new, and every
                            // reader of answers already skips such a row.
                            //
                            // A turn that ended having said NOTHING at all (a
                            // "no reply needed" line acknowledged silently) gets
                            // the same row: it is the durable fact that the turn
                            // ended, the boundary any request bound to it is
                            // settled by — live and after a restart alike.
                            // Without it such a request sat `executing` for good
                            // (F-GOV-233). Only a SETTLED end: a boundary the
                            // vendor will continue past answers nothing yet.
                            let silent_end = matches!(
                                &evt,
                                ThreadEvent::TurnCompleted { continuation, .. }
                                    if continuation.is_settled()
                            ) && turn_last_answer.is_none()
                                && turn_said.is_empty();
                            if released_mid_turn || silent_end {
                                if let Some(dir) = project_dir.as_ref() {
                                    seq = seq.saturating_add(1);
                                    let record = patele_harness::execution::turns_mirror::TurnRecord {
                                        exec_turn_id: thread_event_turn_id(&evt)
                                            .map(str::to_string)
                                            .or_else(|| open_exec_turn.clone()),
                                        continues_exec_turn: open_continues_from.clone(),
                                        turn_id: format!("{session_id}-{seq}"),
                                        ts: chrono::Utc::now(),
                                        vendor: vendor_str(session.vendor).to_string(),
                                        role: session.role.clone(),
                                        user: String::new(),
                                        assistant: String::new(),
                                        usage: turn_terminal_accounting(&evt)
                                            .map(|(_, usage, _)| patele_harness::execution::turn_status::usage_value(usage))
                                            .unwrap_or(serde_json::Value::Null),
                                        status: Some(status.clone()),
                                        tool_calls: Vec::new(),
                                        attachments: Vec::new(),
                                        outcome: None,
                                        error_kind: None,
                                        error: None,
                                        conclusion: match &evt {
                                            ThreadEvent::TurnCompleted { conclusion, .. } => conclusion.clone(),
                                            _ => None,
                                        },
                                    };
                                    match patele_harness::execution::turns_mirror::append_turn(
                                        dir,
                                        &session_id,
                                        &record,
                                    ) {
                                        // The silent turn's row IS its answer: the
                                        // boundary below names it, and only once it
                                        // is on disk (append → notify).
                                        Ok(_) if silent_end => {
                                            turn_covered.push(record.turn_id.clone());
                                            turn_last_answer =
                                                Some((record.turn_id.clone(), String::new()));
                                        }
                                        Ok(_) => {}
                                        Err(err) => {
                                            tracing::warn!(
                                                session = %session_id,
                                                error = %err,
                                                "patele-im: failed to mirror a turn's closing row to turns.jsonl"
                                            );
                                        }
                                    }
                                }
                            }
                            let status_id = format!("gateway-event-{session_id}-status-{vendor_turn}");
                            // The IM status line is text for a phone, and ONLY
                            // for the phone: on the web stream it rendered as a
                            // bubble holding nothing but a status line.
                            if let Some(line) = closing_line {
                                let receipt = GatewayEvent {
                                    interim: false,
                                    id: status_id.clone(),
                                    channel: chat_key.channel.clone(),
                                    chat_id: chat_key.chat_id.clone(),
                                    thread_ts: chat_key.thread.clone(),
                                    content: line,
                                    kind: GatewayEventKind::Answer,
                                    attachments: Vec::new(),
                                    options: Vec::new(),
                                    status: Some(status.clone()),
                                    sid: Some(session_id.clone()),
                                    slug: Some(session.project.clone()),
                                };
                                if !tx.send_delivery_only(receipt) {
                                    break;
                                }
                            }
                            // Every boundary publishes exactly ONE status-bearing
                            // Answer: here, a content-less frame — the one signal
                            // a reader has that the turn is over, since an Answer
                            // without a status is a message the turn said on its
                            // way (#209). Delivered to a web chat that is owed a
                            // receipt; published to every other reader.
                            let owes_closing = released_mid_turn || !turn_had_answer;
                            let frame = GatewayEvent {
                                interim: false,
                                id: status_id,
                                channel: chat_key.channel.clone(),
                                chat_id: chat_key.chat_id.clone(),
                                thread_ts: chat_key.thread.clone(),
                                content: String::new(),
                                kind: GatewayEventKind::Answer,
                                attachments: Vec::new(),
                                options: Vec::new(),
                                status: Some(status),
                                sid: Some(session_id.clone()),
                                slug: Some(session.project.clone()),
                            };
                            let published = if chat_key.channel == "web" && owes_closing {
                                tx.send(frame)
                            } else {
                                tx.send_broadcast_only(frame)
                            };
                            if !published {
                                break;
                            }
                        }
                        if !answer_texts.is_empty()
                            || matches!(&evt, ThreadEvent::TurnCompleted { .. })
                        {
                          let answer_count = answer_texts.len();
                          // The turn's conclusion rides its boundary event and belongs
                          // to the FINAL answer row of the turn only (issue #196).
                          // The vendor's own marker first; else the last message of
                          // the batch this boundary folded — the text after the
                          // last tool call, which is what a bounded excerpt should
                          // lead with (issue #196). Never a copy of the row itself.
                          let turn_conclusion = match &evt {
                              ThreadEvent::TurnCompleted { conclusion, .. } => {
                                  conclusion.clone().or_else(|| held_last.clone())
                              }
                              _ => None,
                          }
                          .filter(|conclusion| {
                              answer_texts
                                  .last()
                                  .is_none_or(|text| conclusion.trim() != text.trim())
                          });
                          for (answer_index, text) in answer_texts.into_iter().enumerate() {
                            let is_final_answer = is_turn_boundary
                                && answer_index.saturating_add(1) == answer_count;
                            // Only a structured turn that goes on after this
                            // message makes it interim (#209); every other
                            // answer ends what its reader is waiting on.
                            let interim = !is_final_answer
                                && structured_turn_open
                                && !session.protocol.is_terminal();
                            // A failure batch leads with what the turn said before
                            // it failed: that row is ordinary narration. Only the
                            // failure row itself closes the turn.
                            let boundary_origin = match &evt {
                                ThreadEvent::TurnFailed { turn_id, .. } if is_final_answer => {
                                    Some(take_turn_origin(&session, Some(turn_id)))
                                }
                                ThreadEvent::Error(_) if is_final_answer => {
                                    Some(take_turn_origin(&session, open_exec_turn.as_deref()))
                                }
                                _ => None,
                            };
                            // ----- ANSWER (or error) -----
                            // Finalize this answer's status epoch first. A message
                            // a structured turn says on its way (#209) only SEALS
                            // the card — the work above it is over, the turn is
                            // not — so no reader takes an interim line for the end
                            // of the turn. Without an open structured turn (or on
                            // the terminal protocol) the answer is the only end
                            // this pump will ever see, and it stays `done`.
                            if progress_on && fold.has_activity() && !fold.done() {
                                if is_final_answer
                                    || !structured_turn_open
                                    || session.protocol.is_terminal()
                                {
                                    fold.mark_done();
                                } else {
                                    fold.seal();
                                }
                                if !flush_progress(
                                    &tx, &session, &session_id, epoch, &fold,
                                    &mut last_sent, &mut last_emit, &mut dirty,
                                ) {
                                    break;
                                }
                                epoch = epoch.saturating_add(1);
                            }
                            fold = crate::progress::ProgressFold::new();
                            dirty = false;
                            last_emit = None;
                            last_sent = None;

                            seq = seq.saturating_add(1);
                            // The turn watchdog reads a move here as "the turn
                            // answered" and disarms: a message the turn says on
                            // its way is not that, or its first line would
                            // silence the stall warning for the rest of the turn.
                            if !interim {
                                session.visible_events.fetch_add(1, Ordering::SeqCst);
                            }
                            let (status, meta_status) = if is_final_answer {
                                let live_status = resolved_thread_status(
                                    Arc::clone(&session.adapter),
                                    session.thread.clone(),
                                    &session_id,
                                )
                                .await;
                                let meta_status =
                                    session_catalog.get(&session_id).map(|entry| entry.meta);
                                let projected = progress_projection.as_ref().and_then(|projection| {
                                    projection.session_snapshot(&session.project, &session_id)
                                });
                                let projected_pricing = projected
                                    .as_ref()
                                    .map(|snapshot| snapshot.pricing(session.vendor));
                                let current_usage =
                                    turn_terminal_accounting(&evt).map(|(_, usage, _)| *usage);
                                let projected_tokens =
                                    projected.as_ref().and_then(|snapshot| snapshot.tokens_total);
                                let projected_cost =
                                    projected_pricing.and_then(|pricing| pricing.cost_usd);
                                let status = patele_harness::TurnStatus {
                                    model: live_status
                                        .model
                                        .clone()
                                        .or_else(|| {
                                            projected.as_ref().and_then(|snapshot| {
                                                snapshot.observed_model.clone()
                                            })
                                        })
                                        .or_else(|| {
                                            meta_status.as_ref().and_then(|meta| {
                                                meta.observed_model
                                                    .clone()
                                                    .or_else(|| meta.model.clone())
                                            })
                                        }),
                                    context: live_status.context,
                                    turn: vendor_turn,
                                    cost_usd: projected_cost.or_else(|| {
                                        let base =
                                            meta_status.as_ref().and_then(|meta| meta.cost_usd);
                                        current_usage
                                            .and_then(|usage| {
                                                patele_cost::resolve_turn_cost(
                                                    &usage,
                                                    session.vendor.cost_vendor(),
                                                    live_status.model.as_deref().unwrap_or(""),
                                                )
                                                .map(|cost| base.unwrap_or(0.0) + cost)
                                            })
                                            .or(base)
                                    }),
                                    tokens_total: projected_tokens.or_else(|| {
                                        let base = meta_status
                                            .as_ref()
                                            .and_then(|meta| meta.tokens_total);
                                        current_usage
                                            .map(|usage| {
                                                base.unwrap_or(0).saturating_add(usage.total())
                                            })
                                            .or(base)
                                    }),
                                };
                                (Some(status), meta_status)
                            } else {
                                (None, None)
                            };
                            let status_line = status.as_ref().map(|status| {
                                patele_harness::render_status_line(
                                    &patele_harness::StatusIdentity {
                                        slug: &session.project,
                                        sid: &session_id,
                                        vendor: vendor_str(session.vendor),
                                        role: &session.role,
                                        title: meta_status
                                            .as_ref()
                                            .and_then(|meta| meta.title.as_deref()),
                                    },
                                    status,
                                )
                            });
                            if let Some(status) = status.as_ref() {
                                turn_last_context_pct =
                                    crate::delegation::context_pct(Some(status));
                            }
                            // v0.8.8 F1 — 落盘这条 assistant 回复到
                            // `.patele/chat/<sid>/turns.jsonl`(生产唯一 live
                            // writer)。这是 SPA / cto agent_read 历史读侧的
                            // 数据源,缺它历史永远为空。`append_turn` 是 O_APPEND
                            // 原子单写(PIPE_BUF-atomic)、不持 gateway 锁,放热路
                            // 径安全;目录已按 sid 隔离,故 TurnRecord 不带
                            // session_id 字段。turn_id 用 pump 内单调 `seq`(每条
                            // ANSWER +1)+ sid 派生,稳定且可 grep,非随机。失败
                            // 只 warn,绝不阻断回复投递。
                            if let Some(dir) = project_dir.as_ref() {
                                let failure = thread_event_failure(&evt).filter(|_| is_final_answer);
                                let record = patele_harness::execution::turns_mirror::TurnRecord {
                                    // Which EXECUTION turn produced this row.
                                    // A restart reconcile rebinds an
                                    // outstanding request to its own answer by
                                    // this id, never by order (issue #201).
                                    exec_turn_id: thread_event_turn_id(&evt)
                                        .map(str::to_string)
                                        .or_else(|| open_exec_turn.clone()),
                                    // The durable chain edge: which turn this
                                    // one was opened to carry on. A restart
                                    // walks it instead of trusting a binding
                                    // whose rebind may not have reached disk
                                    // (GitHub #198/#199).
                                    continues_exec_turn: open_continues_from.clone(),
                                    turn_id: format!("{session_id}-{seq}"),
                                    ts: chrono::Utc::now(),
                                    vendor: vendor_str(session.vendor).to_string(),
                                    // 仅内容标签(state-SoT 的 role 维度在
                                    // progress.jsonl,这里只为历史可读)。
                                    role: session.role.clone(),
                                    user: String::new(),
                                    assistant: text.clone(),
                                    usage: if is_final_answer {
                                        turn_terminal_accounting(&evt)
                                            .map(|(_, usage, _)| patele_harness::execution::turn_status::usage_value(usage))
                                            .unwrap_or(serde_json::Value::Null)
                                    } else {
                                        serde_json::Value::Null
                                    },
                                    status: status.clone(),
                                    tool_calls: Vec::new(),
                                    attachments: Vec::new(),
                                    outcome: failure.map(|_| "failed".to_string()),
                                    error_kind: failure.map(|err| err.kind.clone()),
                                    error: failure.map(|err| err.message.clone()),
                                    conclusion: if is_final_answer {
                                        turn_conclusion.clone()
                                    } else {
                                        None
                                    },
                                };
                                match patele_harness::execution::turns_mirror::append_turn(
                                    dir,
                                    &session_id,
                                    &record,
                                ) {
                                    Ok(_) => {
                                        // v0.9.0 W2 (F2/F7) — ORDERING CONTRACT:
                                        // the child turn is now DURABLY on disk, so
                                        // signal the notifier (which then submits the
                                        // completion turn to the parent). collect
                                        // after a notification is guaranteed to see
                                        // this turn. Fire-and-forget; the notifier
                                        // filters non-watched sids.
                                        //
                                        // v0.9.5 feedback fix — notification unit =
                                        // the TASK: a TurnFailed/Error text IS the
                                        // turn boundary (flush immediately, folding
                                        // any interim notes); an ordinary assistant
                                        // message is only remembered as the boundary
                                        // candidate flushed on `TurnCompleted` above.
                                        let is_boundary_evt = is_final_answer
                                            && matches!(
                                                &evt,
                                                ThreadEvent::TurnFailed { .. }
                                                    | ThreadEvent::Error(_)
                                            );
                                        turn_covered.push(record.turn_id.clone());
                                        if is_boundary_evt {
                                            let notes = turn_notes;
                                            turn_notes = 0;
                                            turn_last_answer = None;
                                            turn_said.clear();
                                            let covered = std::mem::take(&mut turn_covered);
                                            if let Some(dtx) = delegation_tx.as_ref() {
                                                let _ = dtx.send(crate::delegation::DelegationPulse::Signal(crate::delegation::DelegationSignal {
                                                    child_sid: session_id.clone(),
                                                    turn_id: record.turn_id.clone(),
                                                    exec_turn_id: record.exec_turn_id.clone(),
                                                    tail: text.clone(),
                                                    vendor: pump_vendor,
                                                    host: pump_host.clone(),
                                                    boundary: true,
                                                    // A failure ends the work
                                                    // bound to it whatever the
                                                    // vendor still holds.
                                                    continuation: patele_harness::TurnContinuation::Settled,
                                                    vendor_error: true,
                                                    interim_notes: notes,
                                                    covered_turns: covered,
                                                    context_pct: crate::delegation::context_pct(
                                                        status.as_ref(),
                                                    ),
                                                    turn: status
                                                        .as_ref()
                                                        .map(|status| status.turn)
                                                        .unwrap_or(vendor_turn),
                                                    error_kind: record.error_kind.clone(),
                                                    conclusion: None,
                                                }));
                                            }
                                        } else {
                                            // Interim narration: counted and
                                            // remembered as the boundary
                                            // candidate, never signalled. The
                                            // notification unit is the TASK,
                                            // so no watch has woken on a
                                            // mid-turn message since v0.9.5.
                                            turn_notes = turn_notes.saturating_add(1);
                                            turn_last_answer = Some((
                                                record.turn_id.clone(),
                                                text.clone(),
                                            ));
                                            turn_said.push(text.clone());
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            session = %session_id,
                                            error = %err,
                                            "patele-im: failed to mirror turn to turns.jsonl"
                                        );
                                    }
                                }
                                // Refresh last_active/turn_count/cost_usd in
                                // meta.json on turn completion (v0.8.22 P1).
                                refresh_session_activity_meta(
                                    dir,
                                    &session.project,
                                    &session_id,
                                    session.vendor,
                                    progress_projection.as_deref(),
                                    &session_catalog,
                                );
                            }
                            // Resolve the live reply target ONCE (reply_to → owner
                            // fallback) and reuse it for the focus check below. It
                            // carries the session's thread, so on a channel that
                            // threads sessions "focused" means "this thread's
                            // session" and the answer lands in that thread.
                            let chat_key = pump_target(&session);
                            if boundary_origin.is_some() {
                                mirror_last_answer = None;
                            } else {
                                mirror_last_answer = Some((text.clone(), chat_key.clone()));
                            }
                            let channel = chat_key.channel.clone();
                            let chat_id = chat_key.chat_id.clone();
                            let thread_ts = chat_key.thread.clone();
                            // v0.8.10 routing-isolation — when this session is NOT the
                            // chat's current focus (the user has since /use'd or
                            // messaged a different sid), its async answer/error still
                            // lands in the same single IM stream. Prefix the sid +
                            // context so an old session can't masquerade as the current
                            // one; the focused session's own replies stay unlabeled.
                            // turns.jsonl already captured the RAW `text` above — only
                            // the IM `content` is prefixed.
                            let is_focused = current_session.is_focused(&chat_key, &session_id);
                            // v0.8.23 review §3.2-5 (item 2a) — a FOCUSED answer
                            // otherwise carries NO context at all, so the "which
                            // session just answered" question only had an answer for
                            // the out-of-focus case above. Append a compact one-line
                            // echo (`→ slug/sid (role)`) so a multi-session chat
                            // always knows. IM text surface only (`channel != "web"`)
                            // — the web console already shows the session in its own
                            // chrome (per-session tab, project picker). Best-effort
                            // title lookup from the same meta.json this turn just
                            // refreshed above.
                            let content = if is_focused {
                                if channel == "web" {
                                    text.clone()
                                } else {
                                    status_line
                                        .as_ref()
                                        .map(|line| format!("{text}\n\n{line}"))
                                        .unwrap_or_else(|| text.clone())
                                }
                            } else {
                                format!(
                                    "{}{}",
                                    contextual_answer(
                                    &session_id,
                                    &session.project,
                                    session.vendor,
                                    &session.role,
                                    &text,
                                    ),
                                    status_line
                                        .as_ref()
                                        .map(|line| format!("\n\n{line}"))
                                        .unwrap_or_default(),
                                )
                            };
                            // v0.10.1 — a shared IM thread needs an ADDRESSEE,
                            // not just a label. An answer to an INTERNAL turn (a
                            // delegation completion notification, a drained
                            // internal turn) was asked for by patele, not by
                            // anyone in this chat; when the session is also not
                            // the chat's focus, the prefix above was never
                            // isolation — the human just got a second speaker in
                            // their thread, answering a question they never
                            // asked. Keep it in the record (turns.jsonl, above)
                            // and on the SSE fan-out (web console, inline
                            // `wait_seconds` subscriber); drop only the IM leg.
                            // The web console is exempt for the same reason the
                            // context echo above skips it: every session has its
                            // own tab there, so nothing is being talked over.
                            let has_addressee = is_focused
                                || channel == "web"
                                || latest_turn_origin(&session) == TurnOrigin::User;
                            let answer = GatewayEvent {
                                interim,
                                id: format!("gateway-event-{session_id}-{seq}"),
                                channel,
                                chat_id,
                                thread_ts,
                                content,
                                kind: GatewayEventKind::Answer,
                                attachments: Vec::new(),
                                options: Vec::new(),
                                status,
                                sid: Some(session_id.clone()),
                                slug: Some(session.project.clone()),
                            };
                            // Either sink returns false only when the mpsc
                            // consumer is gone (daemon exited) → stop the pump.
                            let delivered = if has_addressee {
                                tx.send(answer)
                            } else {
                                tx.send_broadcast_only(answer)
                            };
                            if !delivered {
                                break;
                            }
                            if let Some(origin) = boundary_origin {
                                mirror_internal_web_answer(
                                    &tx,
                                    mirror_paths.as_ref(),
                                    &session,
                                    &chat_key,
                                    origin,
                                    &session_id,
                                    seq,
                                    &text,
                                );
                            }
                          }
                          if let ThreadEvent::TurnCompleted { turn_id, .. } = &evt {
                            let completed_origin = take_turn_origin(&session, Some(turn_id));
                            let mirror_answer = mirror_last_answer.take();
                            let finished = turn_last_answer.take();
                            let said = std::mem::take(&mut turn_said);
                            let covered = std::mem::take(&mut turn_covered);
                            let notes = turn_notes;
                            turn_notes = 0;
                            if let (Some(dtx), Some((final_turn, _))) =
                                (delegation_tx.as_ref(), finished.as_ref())
                            {
                                // The parent is told the whole turn — every row
                                // it wrote, in order — not the last piece a long
                                // turn happened to end on (#209, issue #192).
                                let parts: Vec<&str> = said.iter().map(String::as_str).collect();
                                let (tail, conclusion) = crate::delegation::fold_turn_answer(
                                    &parts,
                                    turn_conclusion.as_deref(),
                                );
                                let _ = dtx.send(crate::delegation::DelegationPulse::Signal(crate::delegation::DelegationSignal {
                                    child_sid: session_id.clone(),
                                    turn_id: final_turn.clone(),
                                    exec_turn_id: Some(turn_id.clone()),
                                    tail,
                                    vendor: pump_vendor,
                                    host: pump_host.clone(),
                                    boundary: true,
                                    continuation: turn_boundary_continuation(&evt),
                                    vendor_error: false,
                                    interim_notes: notes.saturating_sub(1),
                                    covered_turns: covered,
                                    context_pct: turn_last_context_pct.take(),
                                    turn: vendor_turn,
                                    error_kind: None,
                                    conclusion,
                                }));
                            }
                            if let Some((final_text, reply_to)) = mirror_answer {
                                mirror_internal_web_answer(
                                    &tx,
                                    mirror_paths.as_ref(),
                                    &session,
                                    &reply_to,
                                    completed_origin,
                                    &session_id,
                                    seq,
                                    &final_text,
                                );
                            }
                            structured_turn_open = false;
                            open_exec_turn = None;
                            open_continues_from = None;
                          }
                          if matches!(&evt, ThreadEvent::TurnFailed { .. } | ThreadEvent::Error(_)) {
                            // Cleared here, not only on a durable failure row:
                            // a row that failed to append must not carry this
                            // turn's text into the next one's answer.
                            turn_said.clear();
                            structured_turn_open = false;
                            open_exec_turn = None;
                            open_continues_from = None;
                          }
                          if is_turn_boundary {
                            turn_had_answer = false;
                            released_mid_turn = false;
                            held_since = None;
                          }
                        } else if progress_on && vendor_event {
                            // ----- PROGRESS (IM, unchanged) -----
                            // The fold drives the IM status string; its dirty
                            // signal gates the throttled status edit exactly as
                            // before — IM behavior is byte-identical.
                            if fold.apply(&evt) {
                                dirty = true;
                                // v0.8.19 `/status` — publish the compact
                                // `read×N·bash×M` counts (NOT the full progress
                                // text) for the working line. Same fold, so the
                                // IM status and `/status` can never disagree.
                                if let Ok(mut act) = session.latest_activity.lock() {
                                    *act = fold.compact_counts();
                                }
                                let ready =
                                    last_emit.map(|t| t.elapsed() >= throttle).unwrap_or(true);
                                if ready
                                    && !flush_progress(
                                        &tx, &session, &session_id, epoch, &fold,
                                        &mut last_sent, &mut last_emit, &mut dirty,
                                    )
                                {
                                    break;
                                }
                            }
                            // ----- ACTIVITY (web-only, v0.8.19) -----
                            // Emit the SAME event's structured form, computed by
                            // the shared `progress::activity_for` summarizer. It
                            // fires for EVERY renderable item event (start /
                            // update / complete), independent of whether the
                            // fold bucketed it — both fire. IM drops it (strict
                            // no-op arm); web renders activity cards.
                            if let Some(mut activity) = crate::progress::activity_for(&evt) {
                                if step_turn != epoch {
                                    step_turn = epoch;
                                    step_inputs.clear();
                                    steps_recorded.clear();
                                }
                                activity.step_id =
                                    format!("{step_nonce}-{epoch}-{}", activity.item_id);
                                record_finished_step(
                                    project_dir.as_deref(),
                                    &session_id,
                                    &evt,
                                    &activity,
                                    &mut step_inputs,
                                    &mut steps_recorded,
                                );
                                if !emit_activity(&tx, &session, &session_id, epoch, activity) {
                                    break;
                                }
                            }
                        }
                    }
                    _ = flush, if progress_on && dirty => {
                        if !flush_progress(
                            &tx, &session, &session_id, epoch, &fold,
                            &mut last_sent, &mut last_emit, &mut dirty,
                        ) {
                            break;
                        }
                    }
                    _ = reattach_tick, if !streaming && !closed && detached.is_some() => {
                        // Rebuild against the CURRENT transport. `events()` is
                        // subscription-based on every rebuildable protocol, so
                        // this replays nothing; if the transport is still gone
                        // the new stream simply ends again and the backoff
                        // widens.
                        if let Some((_, attempts)) = detached.as_mut() {
                            *attempts = attempts.saturating_add(1);
                        }
                        events = session.adapter.events(&session.thread);
                        streaming = true;
                    }
                    _ = watchdog_tick => {
                        // Snapshot + release immediately (never hold this
                        // std::sync::Mutex across an .await).
                        let armed = session.watched_turn.lock().ok().and_then(|g| g.clone());
                        match armed {
                            None => {
                                watch_tracked_turn = None;
                                watch_idle = std::time::Duration::ZERO;
                            }
                            Some((turn_id, start_visible)) => {
                                if session.visible_events.load(Ordering::SeqCst) != start_visible {
                                    // The turn already produced a visible answer
                                    // (finished) — clear the arm so a stale one
                                    // is never re-warned, mirroring the pre-fold
                                    // watchdog's own "already answered" early
                                    // return.
                                    if let Ok(mut w) = session.watched_turn.lock() {
                                        *w = None;
                                    }
                                    watch_tracked_turn = None;
                                    watch_idle = std::time::Duration::ZERO;
                                } else if watch_warned_turn.as_deref() != Some(turn_id.as_str()) {
                                    if watch_tracked_turn.as_deref() != Some(turn_id.as_str()) {
                                        // Newly-noticed turn (or the pump only
                                        // just started tracking it) — start its
                                        // idle clock fresh.
                                        watch_tracked_turn = Some(turn_id.clone());
                                        watch_idle = std::time::Duration::ZERO;
                                        watch_last_activity =
                                            session.activity_events.load(Ordering::SeqCst);
                                    } else {
                                        let cur = session.activity_events.load(Ordering::SeqCst);
                                        // Still working if either the event
                                        // counter moved OR a tool/command is
                                        // open (long silent tools are real work).
                                        if cur != watch_last_activity || !open_work_items.is_empty()
                                        {
                                            watch_last_activity = cur;
                                            watch_idle = std::time::Duration::ZERO;
                                        } else {
                                            watch_idle += watch_poll;
                                        }
                                    }
                                    if watch_idle >= watch_timeout {
                                        // A full idle window of total silence —
                                        // ONE-SHOT, warn-only (red line: never
                                        // kill). `emit_turn_stall_warning` never
                                        // interrupts the turn on any protocol.
                                        emit_turn_stall_warning(
                                            &tx, &session, &turn_id, watch_timeout,
                                            progress_path.as_deref(),
                                        );
                                        watch_warned_turn = Some(turn_id);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            // Stream ended — flush any pending progress as a last update.
            if progress_on && dirty {
                let _ = flush_progress(
                    &tx,
                    &session,
                    &session_id,
                    epoch,
                    &fold,
                    &mut last_sent,
                    &mut last_emit,
                    &mut dirty,
                );
            }
        });
        self.event_pumps.insert(pump_key, handle);
    }

    /// v0.8.21 Wave-2 — restore ROUTING + the sid counter (sync). The live map
    /// is left EMPTY; the sids that were live at last persist are stashed in
    /// `restore_pending` for the async
    /// [`reconcile_restored_sessions_shared`](Self::reconcile_restored_sessions_shared)
    /// step to cold-start rebuild from each session's `meta.json` (the SoT).
    /// No session content is read here (spawning is async; load_state is not).
    fn load_state(&mut self) -> Result<()> {
        // Monotonic THREAD-generation counter. Unlike the sid counter it is NOT
        // trusted on its own: the values it hands out are already written into
        // durable records (`status.json` stamps, `meta.model_pinned_generation`),
        // so a wiped or rolled-back file would let a NEW thread reuse a
        // generation an old observation or pin already used — a stale
        // observation would satisfy a pin (silent retune), or a pin above the
        // reset counter would never be satisfiable again. Recover the floor
        // from those records and never move backwards.
        if self.next_generation_path.is_some() {
            let file = self
                .next_generation_path
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|raw| raw.trim().parse::<u64>());
            let (floor, unreadable) = self.observed_generation_floor();
            let (next, recovered) = recovered_generation_counter(
                file.clone(),
                floor,
                unix_seconds_now(),
                unreadable == 0,
            );
            if recovered {
                // A pristine first boot recovers too (there is no file yet) and
                // is not worth a warning; anything with prior state on disk, or
                // a project we could not read, is.
                if floor > 0 || unreadable > 0 || matches!(file, Some(Err(_))) {
                    tracing::warn!(
                        file = ?file,
                        floor,
                        unreadable,
                        next,
                        "patele-im: next-generation counter was missing, corrupt or behind the \
                         durable record; recovering above the wall clock so no thread generation \
                         is reused"
                    );
                } else {
                    tracing::debug!(next, "patele-im: seeding the thread-generation counter");
                }
                // Durable BEFORE it is used, exactly like a minted generation.
                if let Err(error) = self.persist_next_generation_at(next) {
                    tracing::warn!(%error, "patele-im: persisting the recovered counter failed");
                }
            }
            self.next_session_generation = next;
        }
        // Monotonic sid counter — its own file, read independently of routing so
        // a wiped routing table never resets it (red line: sid never reused).
        if let Some(path) = self.next_sid_path.as_ref() {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(n) = raw.trim().parse::<u64>() {
                    self.next_session = n;
                }
            }
        }
        let Some(path) = self.routing_path.as_ref() else {
            return Ok(());
        };
        if !path.exists() {
            self.recover_routing_from_meta();
            return Ok(());
        }
        let raw = std::fs::read_to_string(path)?;
        let saved: RoutingState = serde_json::from_str(&raw)?;
        self.default_project = saved.default_project;
        // A chat's two axes collapse onto one key each (see
        // `ChatKey::focus_key`). The PROJECT tie-break is arbitrary — both
        // values are a project this chat really used, and a wrong pick
        // self-heals on the next `/cd` or `/use` — so take the later row.
        self.current_project
            .load_saved(saved.current_project, |_, _| Some(()));
        // The SESSION choice is not arbitrary: a stale route must never shadow
        // the live one. Disqualify anything this chat cannot address — the
        // SAME predicate `drop_dead_session_routes` prunes by, so a collapse
        // can never pick a row that is deleted moments later while a valid
        // alternative sat beside it. Among the survivors prefer a sid that was
        // resident at last persist (`live_sids`), then the higher sid ordinal:
        // sids are monotonic and never reused, so that is the later-created
        // session. `None` (an unparseable sid) ranks below every real one.
        let live: std::collections::BTreeSet<&str> =
            saved.live_sids.iter().map(String::as_str).collect();
        let routes = self.current_session.clone();
        let mut memo = ProjectPrincipalMemo::new();
        routes.load_saved(saved.current_session, |chat, sid| {
            self.focus_route_is_addressable(chat, sid, &mut memo)
                .then(|| {
                    (
                        live.contains(sid),
                        sid.strip_prefix('s').and_then(|n| n.parse::<u64>().ok()),
                    )
                })
        });
        // Live map stays empty; rebuild happens async from meta.json. Dead-route
        // cleanup is deferred to AFTER rebuild (a route to a sid that fails to
        // rebuild is dropped there), since nothing is live yet at this point.
        self.sessions.clear();
        self.restore_pending = saved.live_sids;
        Ok(())
    }

    /// `routing.json` doesn't exist yet — either this is the daemon's very
    /// first boot, or the file was lost some other way. There is no persisted
    /// live-set to trust, but every session's `meta.json` is real, independent,
    /// on-disk history (written at spawn, per project) — rebuild the live-set
    /// from it rather than starting blank, which would otherwise read as
    /// "every in-flight chat session vanished" the moment routing.json is
    /// absent. A chat's `current_project`/`current_session` FOCUS still starts
    /// blank: `meta.json`'s `owner` tag is deliberately `"channel:chat_id"`
    /// only (project ownership is per-CHAT, see [`ChatKey::identity`]), so it
    /// can't be turned back into the exact `(channel, chat_id, user_id)` key
    /// the routing maps use — guessing would risk steering one user's message
    /// into another user's recovered session. The owner just needs one
    /// `/use <sid>` (surfaced by `/sessions`, which reads the live map this
    /// populates) to reattach.
    ///
    /// `meta.json` now carries `stopped_at`, so a session the owner explicitly
    /// stopped is skipped here instead of being resurrected — the one-off
    /// "stray `/stop` afterwards" cost this used to accept is gone.
    /// The highest thread generation any DURABLE record already claims — every
    /// `meta.model_pinned_generation` and every persisted `status.json` stamp —
    /// together with how many records the scan could NOT read.
    ///
    /// `docs-local/issues/#14②` — these are the two places a generation
    /// outlives the counter, so they are exactly what the counter must not fall
    /// behind. One boot-time scan over the same `list_session_metas` walk
    /// `recover_routing_from_meta` already makes; `(0, 0)` when there is nothing
    /// on disk yet (a first boot).
    ///
    /// The second element is load-bearing: a floor is only a floor if the scan
    /// saw everything, so any unreadable record makes the whole floor
    /// uncertifiable and forces a clock recovery (see
    /// [`recovered_generation_counter`]).
    fn observed_generation_floor(&self) -> (u64, usize) {
        self.observed_generation_floor_with(&DiskSessionRecords)
    }

    /// [`Self::observed_generation_floor`] over an injected reader, so the
    /// "could not read" paths are exercised on ANY uid — a `chmod 000` fixture
    /// silently does nothing as root, which is exactly when CI runs.
    fn observed_generation_floor_with(&self, records: &dyn SessionRecordReader) -> (u64, usize) {
        let mut floor = 0u64;
        let mut unreadable = 0usize;
        for (slug, dir) in &self.projects {
            // A satellite project's `.patele/` lives on the other host by
            // design, so its absence here is expected, not a fault. Either way
            // the clock floor covers what we could not read.
            let remote = !matches!(
                self.project_host_binding(slug),
                Ok((ref host, _)) if host == patele_core::LOCAL_HOST
            );
            let report = |path: PathBuf, error: std::io::Error| {
                if remote {
                    tracing::debug!(
                        %slug, path = %path.display(), %error,
                        "patele-im: session record unreadable for a non-local project"
                    );
                } else {
                    tracing::warn!(
                        %slug, path = %path.display(), %error,
                        "patele-im: session record unreadable; thread generations from these \
                         sessions cannot be seen and the counter recovers from the clock instead"
                    );
                }
            };
            let (metas, failures) = records.metas(dir);
            let mut project_unreadable = failures.len();
            for (path, error) in failures {
                report(path, error);
            }
            for meta in metas {
                floor = floor.max(meta.model_pinned_generation.unwrap_or(0));
                match records.status(dir, &meta.sid) {
                    Ok(Some(status)) => {
                        if let Some(stamp) = status.generation {
                            floor = floor.max(stamp);
                        }
                    }
                    // No snapshot yet — that session has simply never reported.
                    Ok(None) => {}
                    Err(error) => {
                        project_unreadable += 1;
                        report(
                            patele_harness::execution::session_status::status_json_path(
                                dir, &meta.sid,
                            ),
                            error,
                        );
                    }
                }
            }
            if project_unreadable > 0 {
                unreadable += 1;
            }
        }
        (floor, unreadable)
    }

    fn recover_routing_from_meta(&mut self) {
        let mut pending = Vec::new();
        for dir in self.projects.values() {
            for meta in list_session_metas(dir) {
                self.session_catalog.insert(dir, &meta);
                // An external node's metadata describes a process patele never
                // started and whose client died with the daemon; a stopped
                // session is finished. Neither is patele's to reconcile.
                if meta.is_resumable() {
                    pending.push(meta.sid);
                }
            }
        }
        self.restore_pending = pending;
    }

    /// v0.8.21 Wave-2 — persist the ROUTING snapshot (per-chat focus + the
    /// current live-set). Idempotent: always serializes the full current state,
    /// so every call site need only call this after ANY routing / live-map
    /// change without tracking exactly what moved. Session content is NOT
    /// written (it lives in `meta.json`).
    ///
    /// Durability review P0-5: `atomic_write_durable` fsyncs the tmp file
    /// before rename (+ best-effort parent-dir fsync) so a power loss can't
    /// roll `live_sids` back to a stale snapshot.
    fn persist_routing(&self) -> Result<()> {
        let Some(path) = self.routing_path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let saved = RoutingState {
            default_project: self.default_project.clone(),
            current_project: self.current_project.saved_routes(),
            current_session: self.current_session.saved_routes(),
            live_sids: self.sessions.keys().cloned().collect(),
        };
        atomic_write_durable(path, &serde_json::to_vec_pretty(&saved)?)
    }

    async fn persist_latest_routing_shared(gateway: &Arc<tokio::sync::Mutex<Self>>) -> Result<()> {
        let persist_lock = Arc::clone(&gateway.lock().await.routing_persist_lock);
        let _persist = persist_lock.lock().await;
        let write = {
            let guard = gateway.lock().await;
            let Some(path) = guard.routing_path.clone() else {
                return Ok(());
            };
            let saved = RoutingState {
                default_project: guard.default_project.clone(),
                current_project: guard.current_project.saved_routes(),
                current_session: guard.current_session.saved_routes(),
                live_sids: guard.sessions.keys().cloned().collect(),
            };
            (path, serde_json::to_vec_pretty(&saved)?)
        };
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = write.0.parent() {
                std::fs::create_dir_all(parent)?;
            }
            atomic_write_durable(&write.0, &write.1)
        })
        .await
        .map_err(|error| anyhow!("routing persistence task failed: {error}"))?
    }

    async fn persist_prepared_session_meta(
        catalog: Arc<crate::session_catalog::SessionCatalog>,
        cwd: PathBuf,
        meta: SessionMeta,
    ) {
        let sid = meta.sid.clone();
        match tokio::task::spawn_blocking(move || catalog.write(&cwd, &meta)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%sid, %error, "failed to write session meta.json")
            }
            Err(error) => {
                tracing::warn!(%sid, %error, "session metadata task failed")
            }
        }
    }

    /// v0.8.21 Wave-2 — persist the monotonic session-id counter to its own
    /// file. Called right after each `next_session` bump so the counter is
    /// durable BEFORE the sid is used (a spawn failure then leaves a harmless
    /// gap, never a reused sid).
    ///
    /// Durability review P0-5: this is the file whose power-loss rollback
    /// risk is sharpest — a reverted counter means a REUSED sid, breaking
    /// the "sid never reused" invariant. `atomic_write_durable` fsyncs the
    /// tmp file before rename (+ best-effort parent-dir fsync).
    fn persist_next_sid(&self) -> Result<()> {
        let Some(path) = self.next_sid_path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_durable(path, self.next_session.to_string().as_bytes())
    }

    /// [`Self::persist_next_sid`]'s twin for the thread-generation counter.
    /// See [`Self::next_live_generation`] for why it has to survive a restart.
    fn persist_next_generation(&self) -> Result<()> {
        self.persist_next_generation_at(self.next_session_generation)
    }

    fn persist_next_generation_at(&self, value: u64) -> Result<()> {
        let Some(path) = self.next_generation_path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_durable(path, value.to_string().as_bytes())
    }

    fn load_scheduled_state(&mut self) {
        if let Some(path) = self.next_scheduled_path.as_ref() {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(next) = raw.trim().parse::<u64>() {
                    self.next_scheduled = next;
                }
            }
        }
        self.scheduled_items.clear();
        for (project_dir, item) in crate::scheduled::scan_scheduled(&self.projects) {
            if let Some(number) = item
                .id
                .strip_prefix('d')
                .and_then(|n| n.parse::<u64>().ok())
            {
                self.next_scheduled = self.next_scheduled.max(number);
            }
            self.scheduled_items
                .insert(item.id.clone(), ScheduledEntry { project_dir, item });
        }
        // If a surviving queue proves the counter file was stale/missing, repair
        // it before accepting another create. Fired ids still rely on the
        // durable counter, which is written before their queue row is created.
        if let Err(err) = self.persist_next_scheduled() {
            tracing::warn!(error = %err, "failed to repair scheduled-message counter");
        }
        self.gc_failed_scheduled(chrono::Utc::now());
    }

    fn persist_next_scheduled(&self) -> Result<()> {
        let Some(path) = self.next_scheduled_path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_durable(path, self.next_scheduled.to_string().as_bytes())
    }

    fn scheduled_target(&self, sid: &str) -> Result<(String, PathBuf)> {
        if let Some(session) = self.sessions.get(sid) {
            let dir = self
                .projects
                .get(&session.project)
                .cloned()
                .ok_or_else(|| anyhow!("unknown project for session {sid}"))?;
            return Ok((session.project.clone(), dir));
        }
        self.find_meta_for_sid(sid)
            .map(|(slug, dir, _)| (slug, dir))
            .map_err(|_| anyhow!("unknown session: {sid}"))
    }

    fn persist_scheduled_sid(&self, project_dir: &Path, sid: &str) -> Result<()> {
        let mut items = self
            .scheduled_items
            .values()
            .filter(|entry| entry.item.sid == sid)
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        items.sort_by(crate::scheduled::scheduled_order);
        crate::scheduled::write_scheduled(project_dir, sid, &items)
    }

    /// Pending rows visible in a set of projects. `None` means every project
    /// (admin); tenants pass their project ACL set from the REST layer.
    pub fn scheduled_pending_count_in_projects(
        &self,
        visible_projects: Option<&HashSet<String>>,
    ) -> usize {
        self.scheduled_items
            .values()
            .filter(|entry| {
                entry.item.status == crate::scheduled::ScheduledStatus::Pending
                    && visible_projects
                        .map(|projects| projects.contains(&entry.item.project))
                        .unwrap_or(true)
            })
            .count()
    }

    /// List pending and short-lived failed rows for one sid.
    pub fn scheduled_items_for_sid(
        &mut self,
        sid: &str,
    ) -> Result<Vec<crate::scheduled::ScheduledItem>> {
        self.scheduled_target(sid)?;
        self.gc_failed_scheduled(chrono::Utc::now());
        let mut items = self
            .scheduled_items
            .values()
            .filter(|entry| entry.item.sid == sid)
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        items.sort_by(crate::scheduled::scheduled_order);
        Ok(items)
    }

    /// REST/web create. The route supplies its already-resolved visible project
    /// set so the 100-pending human limit is checked atomically under the same
    /// gateway lock as insertion.
    pub fn create_scheduled_message(
        &mut self,
        sid: &str,
        text: String,
        send_at: chrono::DateTime<chrono::Utc>,
        created_by: String,
        visible_projects: Option<&HashSet<String>>,
    ) -> Result<crate::scheduled::ScheduledItem> {
        let visible_count = self.scheduled_pending_count_in_projects(visible_projects);
        self.create_scheduled_message_inner(
            sid,
            text,
            send_at,
            created_by,
            None,
            None,
            visible_count,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_scheduled_message_inner(
        &mut self,
        sid: &str,
        text: String,
        send_at: chrono::DateTime<chrono::Utc>,
        created_by: String,
        reply_channel: Option<String>,
        reply_chat_id: Option<String>,
        visible_pending: usize,
    ) -> Result<crate::scheduled::ScheduledItem> {
        if text.trim().is_empty() {
            return Err(anyhow!("scheduled message text cannot be empty"));
        }
        let now = chrono::Utc::now();
        if send_at <= now {
            return Err(anyhow!("scheduled time must be in the future"));
        }
        if send_at.signed_duration_since(now) > crate::scheduled::MAX_HORIZON {
            return Err(anyhow!("scheduled time must be within 7 days"));
        }
        let (project, project_dir) = self.scheduled_target(sid)?;
        let sid_pending = self
            .scheduled_items
            .values()
            .filter(|entry| {
                entry.item.sid == sid
                    && entry.item.status == crate::scheduled::ScheduledStatus::Pending
            })
            .count();
        if sid_pending >= crate::scheduled::MAX_PENDING_PER_SID {
            return Err(anyhow!(
                "session {sid} already has {} pending scheduled messages (limit {})",
                sid_pending,
                crate::scheduled::MAX_PENDING_PER_SID
            ));
        }
        if visible_pending >= crate::scheduled::MAX_PENDING_VISIBLE {
            return Err(anyhow!(
                "this chat already sees {} pending scheduled messages (limit {})",
                visible_pending,
                crate::scheduled::MAX_PENDING_VISIBLE
            ));
        }

        self.next_scheduled += 1;
        // Counter durability comes before queue insertion: a later write failure
        // burns a harmless gap but can never reuse the id.
        self.persist_next_scheduled()?;
        let item = crate::scheduled::ScheduledItem {
            id: format!("d{}", self.next_scheduled),
            sid: sid.to_string(),
            project,
            text,
            send_at,
            created_at: now,
            created_by,
            status: crate::scheduled::ScheduledStatus::Pending,
            fail_reason: None,
            failed_at: None,
            reply_channel,
            reply_chat_id,
        };
        self.scheduled_items.insert(
            item.id.clone(),
            ScheduledEntry {
                project_dir: project_dir.clone(),
                item: item.clone(),
            },
        );
        if let Err(err) = self.persist_scheduled_sid(&project_dir, sid) {
            self.scheduled_items.remove(&item.id);
            return Err(err);
        }
        self.emit_scheduled_progress(
            &item,
            patele_harness::execution::progress_bridge::SCHEDULED_ENQUEUED,
            None,
        );
        self.emit_scheduled_changed(&item);
        self.scheduled_notify.notify_one();
        Ok(item)
    }

    /// Cancel/dismiss one pending or failed row. The sid is part of the REST
    /// resource address and prevents a globally-valid id being cancelled under
    /// another session path.
    pub fn cancel_scheduled_message(
        &mut self,
        sid: &str,
        id: &str,
    ) -> Result<crate::scheduled::ScheduledItem> {
        let entry = self
            .scheduled_items
            .get(id)
            .filter(|entry| entry.item.sid == sid)
            .cloned()
            .ok_or_else(|| anyhow!("unknown scheduled message: {id}"))?;
        self.scheduled_items.remove(id);
        if let Err(err) = self.persist_scheduled_sid(&entry.project_dir, sid) {
            self.scheduled_items.insert(id.to_string(), entry.clone());
            return Err(err);
        }
        self.emit_scheduled_progress(
            &entry.item,
            patele_harness::execution::progress_bridge::SCHEDULED_CANCELLED,
            None,
        );
        self.emit_scheduled_changed(&entry.item);
        self.scheduled_notify.notify_one();
        Ok(entry.item)
    }

    fn emit_scheduled_progress(
        &self,
        item: &crate::scheduled::ScheduledItem,
        event: &str,
        reason: Option<&str>,
    ) {
        let Some(paths) = self.project_paths.as_ref() else {
            return;
        };
        let preview = crate::scheduled::preview(&item.text);
        let row = patele_harness::execution::progress_bridge::build_scheduled_event(
            event,
            &item.id,
            &item.sid,
            &item.send_at.to_rfc3339(),
            (!preview.is_empty()).then_some(preview.as_str()),
            reason,
        );
        if let Err(err) =
            patele_core::progress::append_event(&paths.progress_jsonl(&item.project), &row)
        {
            tracing::warn!(id = %item.id, sid = %item.sid, error = %err, "append scheduled progress failed");
        }
    }

    fn emit_scheduled_changed(&self, item: &crate::scheduled::ScheduledItem) {
        let _ = self.events_broadcast.send(GatewayEvent {
            interim: false,
            id: format!("scheduled-changed-{}-{}", item.sid, item.id),
            channel: "web".to_string(),
            chat_id: "web-api".to_string(),
            thread_ts: None,
            content: String::new(),
            kind: GatewayEventKind::ScheduledChanged,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(item.sid.clone()),
            slug: Some(item.project.clone()),
        });
    }

    fn gc_failed_scheduled(&mut self, now: chrono::DateTime<chrono::Utc>) {
        let expired = self
            .scheduled_items
            .iter()
            .filter(|(_, entry)| entry.item.failed_expired(now))
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect::<Vec<_>>();
        for (id, entry) in expired {
            self.scheduled_items.remove(&id);
            if let Err(err) = self.persist_scheduled_sid(&entry.project_dir, &entry.item.sid) {
                tracing::warn!(id = %id, error = %err, "persist scheduled failed-item GC failed");
                self.scheduled_items.insert(id, entry);
                continue;
            }
            self.emit_scheduled_changed(&entry.item);
        }
    }

    fn next_scheduled_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.scheduled_items
            .values()
            .filter_map(|entry| match entry.item.status {
                crate::scheduled::ScheduledStatus::Pending => Some(entry.item.send_at),
                crate::scheduled::ScheduledStatus::Failed => entry
                    .item
                    .failed_at
                    .map(|at| at + crate::scheduled::FAILED_RETENTION),
            })
            .min()
    }

    async fn fire_due_scheduled(&mut self, now: chrono::DateTime<chrono::Utc>) {
        let mut due = self
            .scheduled_items
            .values()
            .filter(|entry| {
                entry.item.status == crate::scheduled::ScheduledStatus::Pending
                    && entry.item.send_at <= now
                    && !self.scheduled_firing.contains(&entry.item.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        due.sort_by(|a, b| crate::scheduled::scheduled_order(&a.item, &b.item));
        for entry in due {
            if now.signed_duration_since(entry.item.send_at) > crate::scheduled::MAX_CATCH_UP_AGE {
                self.fail_scheduled(
                    &entry.item.id,
                    "catch-up is older than 24 hours".to_string(),
                );
                continue;
            }
            // In flight BEFORE the submit: whatever happens after this point,
            // the row is not picked up again by a later pass.
            self.scheduled_firing.insert(entry.item.id.clone());
            // One poison row must cost that row, not every later due row (a
            // panic escaping here would restart the scheduler on the same
            // sorted batch, forever).
            let result = crate::supervise::contain_panic(
                "scheduled scheduler",
                &entry.item.id,
                self.submit_scheduled_user_turn(&entry.item),
            )
            .await;
            match result {
                Some(Ok(())) => self.complete_scheduled_fire(&entry),
                Some(Err(err)) => self.fail_scheduled(&entry.item.id, format!("{err:#}")),
                None => self.fail_scheduled(&entry.item.id, "panicked while firing".to_string()),
            }
            self.scheduled_firing.remove(&entry.item.id);
        }
    }

    async fn submit_scheduled_user_turn(
        &mut self,
        item: &crate::scheduled::ScheduledItem,
    ) -> Result<()> {
        let chat = match (&item.reply_channel, &item.reply_chat_id) {
            (Some(channel), Some(chat_id)) => ChatKey::new(channel, chat_id, chat_id),
            _ => web_api_chat(),
        };
        match self
            .submit_resolved(
                &chat,
                &item.sid,
                "",
                item.text.clone(),
                TurnIntent::from_origin(TurnOrigin::User),
                true,
            )
            .await?
        {
            SubmitResult::Turn { .. } | SubmitResult::Queued { .. } => Ok(()),
            SubmitResult::Directive(_) => Err(anyhow!("scheduled body was parsed as a directive")),
        }
    }

    fn complete_scheduled_fire(&mut self, entry: &ScheduledEntry) {
        self.scheduled_items.remove(&entry.item.id);
        if let Err(err) = self.persist_scheduled_sid(&entry.project_dir, &entry.item.sid) {
            tracing::warn!(id = %entry.item.id, error = %err, "persist fired scheduled removal failed");
        }
        self.emit_scheduled_progress(
            &entry.item,
            patele_harness::execution::progress_bridge::SCHEDULED_FIRED,
            None,
        );
        self.emit_scheduled_changed(&entry.item);
    }

    fn fail_scheduled(&mut self, id: &str, reason: String) {
        let Some(mut entry) = self.scheduled_items.get(id).cloned() else {
            return;
        };
        entry.item.status = crate::scheduled::ScheduledStatus::Failed;
        entry.item.fail_reason = Some(reason.clone());
        entry.item.failed_at = Some(chrono::Utc::now());
        self.scheduled_items.insert(id.to_string(), entry.clone());
        if let Err(err) = self.persist_scheduled_sid(&entry.project_dir, &entry.item.sid) {
            tracing::warn!(id = %id, error = %err, "persist scheduled failure failed");
        }
        self.emit_scheduled_progress(
            &entry.item,
            patele_harness::execution::progress_bridge::SCHEDULED_FAILED,
            Some(&reason),
        );
        self.emit_scheduled_changed(&entry.item);
        if let (Some(channel), Some(chat_id)) =
            (&entry.item.reply_channel, &entry.item.reply_chat_id)
        {
            // The notice is about this session, so it goes to the thread the
            // session lives in (on a channel that threads sessions).
            let target =
                self.with_bound_thread(ChatKey::new(channel, chat_id, chat_id), &entry.item.sid);
            self.emit_user_signal(GatewayEvent {
                interim: false,
                id: format!("scheduled-failed-{}", entry.item.id),
                channel: target.channel,
                chat_id: target.chat_id,
                thread_ts: target.thread,
                content: format!(
                    "⏰ {} failed to send to {}: {} (kept in /inbox for 24h)",
                    entry.item.id, entry.item.sid, reason
                ),
                kind: GatewayEventKind::Answer,
                attachments: Vec::new(),
                options: Vec::new(),
                status: None,
                sid: Some(entry.item.sid.clone()),
                slug: Some(entry.item.project.clone()),
            });
        }
    }

    /// Lightweight wakeable next-fire task. It sleeps until the earliest UTC
    /// deadline and is notified on every queue mutation; there is no periodic
    /// orchestrator tick.
    pub async fn run_scheduled_scheduler(gateway: Arc<tokio::sync::Mutex<Self>>) {
        let notify = { Arc::clone(&gateway.lock().await.scheduled_notify) };
        loop {
            let next = {
                let mut guard = gateway.lock().await;
                let now = chrono::Utc::now();
                guard.gc_failed_scheduled(now);
                if guard.next_scheduled_at().is_some_and(|at| at <= now) {
                    guard.fire_due_scheduled(now).await;
                }
                guard.next_scheduled_at()
            };
            match next {
                Some(at) => {
                    let delay = at
                        .signed_duration_since(chrono::Utc::now())
                        .to_std()
                        .unwrap_or_default();
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = notify.notified() => {}
                    }
                }
                None => notify.notified().await,
            }
        }
    }

    /// Process restart catch-up before the general live-session restore. A due
    /// target cold-resumes itself through `submit_resolved`; the subsequent
    /// restore sees it in the live map and skips a duplicate spawn.
    pub async fn catch_up_scheduled(gateway: Arc<tokio::sync::Mutex<Self>>) {
        let mut guard = gateway.lock().await;
        let now = chrono::Utc::now();
        guard.gc_failed_scheduled(now);
        guard.fire_due_scheduled(now).await;
    }

    /// v0.8.8 bug-fix — persist the USER side of a turn to
    /// `.patele/chat/<sid>/turns.jsonl`. The event pump only observes ANSWER
    /// events, so it writes assistant-only records; without this the user's
    /// prompts never land in the mirror and a session reopened from history
    /// (`GET /sessions/{sid}`) shows only the agent's replies (the user's
    /// messages "disappear" on session switch). Appended at submit time as a
    /// user-only record keyed by the submission's unique input id; the pump
    /// later appends the assistant-only vendor-turn record. `historyToRows`
    /// renders both in append order without duplicate row keys when several
    /// inputs join one vendor turn. Best-effort: warns on failure, never blocks
    /// the turn; holds no gateway lock (O_APPEND atomic write).
    fn mirror_user_turn(&self, session: &GatewaySession, user_text: &str, turn_id: &str) {
        if user_text.is_empty() {
            return;
        }
        let Some(project_dir) = self.projects.get(&session.project).cloned() else {
            return;
        };
        // v0.8.22 P1 — the session's default title = a rule-based truncation
        // of its FIRST user message (never an LLM call — pure string logic).
        // Gated on `title.is_none()` so this only ever fires once: a vendor
        // title adopted at import, or an earlier `/rename`, already occupies
        // the slot and is left alone (`apply_title`'s precedence would reject
        // an Auto write over either anyway — this check just skips the
        // redundant meta.json read/write on every later turn).
        if let Some(mut meta) = self
            .session_catalog
            .find_or_load(&session.id, &self.projects)
            .map(|entry| entry.meta)
        {
            if meta.title.is_none() {
                if let Some(candidate) = truncate_title(user_text) {
                    if apply_title(&mut meta, candidate, TitleSource::Auto) {
                        let _ = self.persist_session_meta(&project_dir, &meta);
                    }
                }
            }
        }
        let record = patele_harness::execution::turns_mirror::TurnRecord {
            exec_turn_id: None,
            turn_id: turn_id.to_string(),
            ts: chrono::Utc::now(),
            vendor: vendor_str(session.vendor).to_string(),
            role: session.role.clone(),
            user: user_text.to_string(),
            assistant: String::new(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        };
        if let Err(err) =
            patele_harness::execution::turns_mirror::append_turn(&project_dir, &session.id, &record)
        {
            tracing::warn!(
                session = %session.id,
                error = %err,
                "patele-im: failed to mirror user turn to turns.jsonl"
            );
        }
    }

    async fn submit_to_current(
        &mut self,
        chat: &ChatKey,
        message_id: &str,
        payload: String,
    ) -> Result<Vec<String>> {
        let session_id = self
            .current_session
            .get(chat)
            .ok_or_else(|| anyhow!("no current session for chat"))?;
        // Both user-entry legs (this IM path and the web `submit_to_sid`) drive
        // a session through the SAME `submit_resolved` core, so directive
        // handling can never drift between them — the bug this unification
        // closed: the web leg used to skip the directive parse and ship
        // `/model …` to the agent as literal text. The IM handler returns the
        // synchronous receipts up the inbound stack to send over the channel;
        // an async turn's answer streams over the event sink (empty Vec here).
        // `message_id` (the inbound IM message) seeds the 👀 ack reaction when a
        // real turn is submitted (empty for the web leg → no reaction).
        match self
            .submit_resolved(
                chat,
                &session_id,
                message_id,
                payload,
                TurnIntent::from_origin(TurnOrigin::User),
                false,
            )
            .await?
        {
            SubmitResult::Directive(replies) => Ok(replies),
            SubmitResult::Turn { drained, .. } => Ok(drained),
            SubmitResult::Queued { receipt, .. } => Ok(vec![receipt]),
        }
    }

    /// Transparently re-establish a session whose underlying child has exited
    /// (crash / OOM / a long idle window) — the "会话 = resume-by-session-id"
    /// red line for the dead-child case. Re-spawns via the resume-aware
    /// `start_thread` with the SAME sid (→ same deterministic vendor uuid →
    /// `--resume`), REUSING the session's project / role / vendor / protocol /
    /// permission posture / cto-gate secret, so the Anthropic conversation
    /// resumes from its transcript (context preserved). The fresh handle/adapter
    /// are swapped into the existing [`GatewaySession`] IN PLACE (every
    /// Arc-shared cell — `reply_to` / counters — survives); the stale event pump
    /// (already ending on the closed transport) is dropped and a fresh one is
    /// bound to the resumed transport. NOT a `/new`: same sid, same identity, no
    /// fresh context.
    ///
    /// LOCK SCOPE (v0.9 T2): three-phase plan → spawn → apply, same shape as
    /// [`Self::start_session`] / [`Self::handle_message_shared`]. The slow
    /// `start_thread` await does **not** need the gateway lock structurally —
    /// [`Self::resume_dead_session_shared`] is the lock-free entry (claim sid →
    /// brief plan lock → spawn with no gateway lock → brief apply lock). This
    /// `&mut self` form still composes the three phases under whatever outer
    /// caller lock is held (submit / directive paths today).
    ///
    /// LOCK ORDER (v0.9 T2 review fix): the per-sid [`SpawnClaims`] claim is
    /// acquired strictly BEFORE the gateway lock (see the shared flavor) and
    /// must NEVER be awaited while holding it. This `&mut self` form runs
    /// under the caller's gateway lock, so it takes NO claim — awaiting one
    /// here ABBA-deadlocks against a shared-flavor resume that holds the claim
    /// and is waiting for the gateway lock to plan/apply. Races with such a
    /// concurrent resume are instead resolved by the generation check in
    /// [`Self::apply_resume_dead_session`]: worst case one freshly spawned
    /// thread loses and is discarded via `close_thread` (never a zombie).
    async fn resume_dead_session(&mut self, session_id: &str) -> Result<()> {
        let Some(plan) = self.plan_resume_dead_session(session_id)? else {
            // Concurrent resume finished first; child is already live.
            return Ok(());
        };
        let thread = Self::spawn_for_resume_plan(&plan).await?;
        self.apply_resume_dead_session(plan, thread).await
    }

    /// v0.9 T2 — shared-handle flavor of dead-child resume: holds the gateway
    /// lock only across plan + apply; the slow `start_thread` runs with **no**
    /// gateway lock. Per-sid single-flight via `SpawnClaims::lock_for_sid`.
    pub async fn resume_dead_session_shared(
        gateway: Arc<tokio::sync::Mutex<Gateway>>,
        session_id: &str,
    ) -> Result<()> {
        Self::resume_dead_session_shared_with_deadline(
            gateway,
            session_id,
            GatewayDeadline::start(),
        )
        .await
    }

    async fn resume_dead_session_shared_with_deadline(
        gateway: Arc<tokio::sync::Mutex<Gateway>>,
        session_id: &str,
        deadline: GatewayDeadline,
    ) -> Result<()> {
        let claims = Arc::clone(&deadline.lock(&gateway).await?.spawn_claims);
        let _claim =
            tokio::time::timeout_at(deadline.expires_at.into(), claims.lock_for_sid(session_id))
                .await
                .map_err(|_| GatewayRequestError::QueueDeadline)?;
        let plan = {
            let mut g = deadline.lock(&gateway).await?;
            g.plan_resume_dead_session(session_id)?
        };
        let Some(plan) = plan else {
            return Ok(());
        };
        // Slow part — deliberately NO gateway lock held here.
        deadline.ensure_vendor_phase_can_start()?;
        let thread = Self::spawn_for_resume_plan(&plan)
            .await
            .map_err(|error| GatewayRequestError::SessionResumeFailed(error.to_string()))?;
        gateway
            .lock()
            .await
            .apply_resume_dead_session(plan, thread)
            .await
    }

    /// v0.9 T2 — sync plan half of dead-child resume. Snapshots spawn inputs +
    /// a generation marker from the current thread. Returns `Ok(None)` when the
    /// child is already live (a concurrent resume already finished). Does **not**
    /// claim the sid (claim is async; the shared/`&mut self` wrappers own it).
    fn plan_resume_dead_session(&mut self, session_id: &str) -> Result<Option<ResumeDeadPlan>> {
        let s = self
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("session vanished: {session_id}"))?;
        // Second waiter after a concurrent resume: re-plan finds the child live.
        if s.adapter.thread_is_live(&s.thread) {
            return Ok(None);
        }
        let project = s.project.clone();
        let role = s.role.clone();
        let owner = s.owner.clone();
        let vendor = s.vendor;
        let protocol = s.protocol;
        let host = s.host.clone();
        let permission_mode = s.permission_mode;
        let secret = s.secret.clone();
        let fenced_generation = s.generation;
        // Sync a possibly-registered-after-start project from the config.yaml
        // SoT before the lookup (mirrors start_session / `/role`).
        self.ensure_project_loaded(&project);
        let cwd = self
            .projects
            .get(&project)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project: {project}"))?;
        let role_detail = ensure_role_exists(&cwd, &role)?;
        // Both tuning axes, one precedence — see `respawn_tuning`. `mode` has
        // no observed counterpart, so it replays from `meta` verbatim.
        let meta = self
            .session_catalog
            .find_or_load(session_id, &self.projects)
            .map(|entry| entry.meta);
        let mode = meta.as_ref().and_then(|m| m.mode.clone());
        let (model_id, effort) = respawn_tuning(
            &cwd,
            session_id,
            RespawnModel::Replay {
                role_detail: role_detail.as_ref(),
            },
            &meta
                .as_ref()
                .map(RespawnMetaTuning::from_meta)
                .unwrap_or_default(),
        );
        let (host, wire_slug) = self.ensure_session_host_binding(&project, &host)?;
        // Reuse the existing secret: the resumed child's env is re-stamped with
        // it, so pane-env and the cto-gate map stay in lockstep (no fresh mint →
        // no stored-secret update).
        let adapter = (self.adapter_factory)(vendor, protocol);
        // Mint the resumed THREAD's generation HERE, once: it rides the
        // `SpawnCtx` so every observation this thread persists carries it, and
        // apply installs this same value on the live entry (issue #14②).
        let generation = self.next_live_generation();
        Ok(Some(ResumeDeadPlan {
            session_id: session_id.to_string(),
            project,
            role,
            owner,
            vendor,
            protocol,
            host,
            wire_slug,
            permission_mode,
            secret,
            cwd,
            model_id,
            effort,
            mode,
            adapter,
            fenced_generation,
            generation,
            patele_root: self.project_paths.as_ref().map(|p| p.root.clone()),
            remote_proxy: self.remote_host_proxy.clone(),
        }))
    }

    /// v0.9 T2 — the SLOW await for a [`ResumeDeadPlan`]. Self-less so a caller
    /// can run it with NO gateway lock held — same SpawnCtx assembly as the
    /// resume path of [`Self::spawn_session_thread`].
    async fn spawn_for_resume_plan(plan: &ResumeDeadPlan) -> Result<ThreadHandle, HarnessError> {
        // v0.9.0 W3 (G10) — re-gate a non-local host right before the spawn;
        // see `spawn_for_plan`'s doc for the full contract.
        let remote = crate::remote_host::regate_remote_host(
            plan.patele_root.as_deref(),
            &plan.host,
            &plan.wire_slug,
            plan.vendor,
            plan.protocol,
            plan.remote_proxy.as_ref(),
        )
        .await
        .map_err(|e| HarnessError::SpawnFailed(format!("remote host re-gate: {e:#}")))?;
        plan.adapter
            .start_thread(
                &AgentSpecBrief {
                    role: plan.role.clone(),
                },
                &SpawnCtx {
                    generation: plan.generation,
                    slug: plan.project.clone(),
                    sid: plan.session_id.clone(),
                    owner: plan.owner.identity(),
                    cwd: plan.cwd.clone(),
                    project_dir: plan.cwd.clone(),
                    extra_args: vec![],
                    model_id: plan.model_id.clone(),
                    effort: plan.effort.clone(),
                    mode: plan.mode.clone(),
                    permission_mode: plan.permission_mode,
                    secret: plan.secret.clone(),
                    remote,
                },
            )
            .await
    }

    /// v0.9 T2 — re-lock apply after a dead-child spawn. Verifies the session
    /// still exists and the generation marker still matches; if not (stopped /
    /// replaced meanwhile) closes the freshly spawned thread and returns Err
    /// without inserting a zombie. On match: swap thread/adapter in place and
    /// abort + respawn the event pump.
    async fn apply_resume_dead_session(
        &mut self,
        plan: ResumeDeadPlan,
        thread: ThreadHandle,
    ) -> Result<()> {
        let ResumeDeadPlan {
            session_id,
            project,
            role,
            owner: _,
            vendor,
            protocol,
            host: _,
            wire_slug: _,
            permission_mode: _,
            secret: _,
            cwd,
            model_id: _,
            effort: _,
            mode: _,
            adapter,
            fenced_generation,
            generation,
            patele_root: _,
            remote_proxy: _,
        } = plan;
        let still_matches = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.generation == fenced_generation);
        if !still_matches {
            // Session was stopped or its thread was replaced while we spawned —
            // do NOT insert a zombie; close the fresh thread gracefully.
            let orphan_adapter = Arc::clone(&adapter);
            let orphan_thread = thread.clone();
            tokio::spawn(async move {
                let _ = orphan_adapter.close_thread(&orphan_thread).await;
            });
            tracing::warn!(
                session_id = %session_id,
                vendor = ?vendor,
                protocol = ?protocol,
                "patele-im: discarded resumed thread (session gone or replaced during spawn)"
            );
            return Err(GatewayRequestError::SessionGenerationConflict(session_id).into());
        }
        // Swap the fresh handle/adapter into the existing GatewaySession in
        // place — every Arc-shared cell (owner / reply_to / counters) survives.
        // Turn lifecycle (turn_started_at / latest_activity) is owned by the
        // submit flow + the pump, so resume leaves it ALONE: the turn path
        // re-stamps turn_started_at itself, and clearing it here would race the
        // in-flight reactive retry (a turn IS running when that path resumes).
        // Install the generation the PLAN minted — the same one the resumed
        // thread was spawned with, so `GatewaySession.generation` and the
        // stamps in this session's `status.json` agree (issue #14②). Minting a
        // second one here is what made them disagree.
        self.rekey_vendor_uuid(&session_id, &cwd, &thread);
        if let Some(s) = self.sessions.get_mut(&session_id) {
            s.thread = thread;
            s.adapter = adapter;
            s.generation = generation;
        }
        // Drop the stale pump (its task is already ending — it was bound to the
        // now-closed transport) so spawn_event_pump installs a fresh one on the
        // resumed transport (it early-returns while a handle is still keyed).
        if let Some(old) = self.event_pumps.remove(&session_id) {
            old.abort();
        }
        self.spawn_event_pump(&session_id);
        // Note: do NOT drain pending turns here — apply_resume is often
        // called from inside submit_resolved (ThreadDied retry). Draining
        // would recurse. Fresh-start path drains after spawn_event_pump.
        tracing::info!(
            session_id = %session_id,
            project = %project,
            role = %role,
            vendor = ?vendor,
            protocol = ?protocol,
            "patele-im: resumed dead session in place (child had exited)"
        );
        Ok(())
    }

    /// Build the [`SpawnCtx`] for a session thread and start it via the
    /// (vendor, protocol) adapter — the SINGLE assembly point every spawn site
    /// shares (fresh `/new` `start_session`, `/role` re-spawn
    /// `switch_current_role`, dead-child [`resume_dead_session`]) so the ctx
    /// fields can't drift between them. Returns the bound adapter + handle; the
    /// caller records them (insert a fresh [`GatewaySession`], or swap in place).
    #[allow(clippy::too_many_arguments)]
    async fn spawn_session_thread(
        &self,
        vendor: AgentVendor,
        protocol: SessionProtocol,
        role: &str,
        slug: &str,
        sid: &str,
        owner: &ChatKey,
        cwd: PathBuf,
        model_id: Option<String>,
        // Replayed from `meta.effort` — a re-spawn must not reset the axis the
        // caller picked (`/role` swaps the ROLE, not the reasoning level).
        effort: Option<String>,
        // Replayed from `meta.mode`, same contract.
        mode: Option<String>,
        permission_mode: PermissionMode,
        secret: String,
        host: &str,
        // The THREAD generation this spawn is (`docs-local/issues/#14②`);
        // stamped onto every observation the new thread persists.
        generation: u64,
    ) -> Result<(Arc<dyn HarnessAdapter + Send + Sync>, ThreadHandle), HarnessError> {
        let (bound_host, wire_slug) = self
            .ensure_session_host_binding(slug, host)
            .map_err(|e| HarnessError::SpawnFailed(e.to_string()))?;
        // v0.9.0 W3 (G10) — a `/role` switch re-spawns the SAME sid on the
        // SAME host; re-gate a non-local host here too (same contract as
        // `spawn_for_plan`/`spawn_for_resume_plan` — this is, in effect, a
        // third rebuild path).
        let remote = crate::remote_host::regate_remote_host(
            self.project_paths.as_ref().map(|p| p.root.as_path()),
            &bound_host,
            &wire_slug,
            vendor,
            protocol,
            self.remote_host_proxy.as_ref(),
        )
        .await
        .map_err(|e| HarnessError::SpawnFailed(format!("remote host re-gate: {e:#}")))?;
        let adapter = (self.adapter_factory)(vendor, protocol);
        let thread = adapter
            .start_thread(
                &AgentSpecBrief {
                    role: role.to_string(),
                },
                &SpawnCtx {
                    generation,
                    slug: slug.to_string(),
                    sid: sid.to_string(),
                    owner: owner.identity(),
                    cwd: cwd.clone(),
                    project_dir: cwd,
                    extra_args: vec![],
                    model_id,
                    effort,
                    mode,
                    permission_mode,
                    secret,
                    remote,
                },
            )
            .await?;
        Ok((adapter, thread))
    }

    /// Probe the session's liveness and transparently [`resume_dead_session`] it
    /// if its child has died. A no-op for a live session (the hot path) and for
    /// adapters that never silently die (default `thread_is_live` → `true`).
    ///
    /// This PRE-CHECK guards the DIRECTIVE path (`/compact`, `/clear`, …): a
    /// directive can have side effects, so it must NOT be blindly retried on a
    /// failure — probe-then-dispatch is the safe shape. The TURN path takes the
    /// opposite, race-free shape (submit → on [`HarnessError::ThreadDied`]
    /// resume + retry once): a turn is idempotent on a dead-before-delivery
    /// signal, so reacting to the failure closes the probe→send TOCTOU window a
    /// pre-check inherently leaves open.
    async fn ensure_session_live(&mut self, session_id: &str, chat: &ChatKey) -> Result<()> {
        // Deepest rung: a session absent from the live map entirely (evicted /
        // restart-rebuild-failed / stopped) is cold-resumed from meta.json, so a
        // directive (`/model`, …) revives a "disappeared" session exactly like a
        // turn does. Err for a genuinely unknown sid.
        self.cold_resume_absent_sid(session_id, chat).await?;
        let alive = match self.sessions.get(session_id) {
            Some(s) => s.adapter.thread_is_live(&s.thread),
            // Vanished post-resume (race) → let the caller surface its error.
            None => return Ok(()),
        };
        if !alive {
            self.resume_dead_session(session_id).await?;
        }
        Ok(())
    }

    /// Resume-by-sid, deepest rung: if `sid` is ABSENT from the live map —
    /// evicted for capacity, dropped by a daemon restart whose rebuild failed,
    /// or explicitly stopped — cold-resume it from its on-disk `meta.json` (a
    /// fresh live thread), binding replies to `reply_to`. A no-op when the sid
    /// is already in the map (a live / in-map-dead session is handled by the
    /// caller's own live/dead ladder). `Err` only for a genuinely unknown sid
    /// (no meta). This is the deeper twin of [`resume_dead_session`]: keeping
    /// BOTH rungs in the shared submit core ([`submit_resolved`] + the directive
    /// path's [`ensure_session_live`]) means every submit-by-sid path — IM
    /// current-session, `@handle`, MCP `agent`, the web turn — revives
    /// a session that left the live map identically, rather than each frontend
    /// special-casing it. ACL is the caller's concern (each frontend gates who
    /// may address a sid before reaching the submit core).
    async fn cold_resume_absent_sid(&mut self, sid: &str, reply_to: &ChatKey) -> Result<()> {
        if self.sessions.contains_key(sid) {
            return Ok(());
        }
        let (slug, cwd, meta) = self
            .find_meta_for_sid(sid)
            .map_err(|_| anyhow!("unknown session: {sid}"))?;
        self.rebuild_session_from_meta(&slug, cwd, &meta, reply_to.clone())
            .await
    }

    /// Shared submit core (sid already resolved). A single-line `/command` is a
    /// session directive interpreted by the owning adapter — the only thing
    /// that knows its vendor's command surface (`/model` → `set_model`, etc.);
    /// anything else (incl. multi-line text starting with `/`, e.g. a pasted
    /// path / code block) is ordinary user text submitted as a turn. `chat` is
    /// the reply target written to the session's `reply_to`. Returns either the
    /// directive's synchronous receipts or the new turn's id + any sink-less
    /// drained answer; each caller takes the leg it needs (IM returns the
    /// replies; the web/MCP leg returns the turn id and SSE-emits the receipts).
    async fn submit_resolved(
        &mut self,
        chat: &ChatKey,
        session_id: &str,
        message_id: &str,
        payload: String,
        intent: TurnIntent,
        literal_user_text: bool,
    ) -> Result<SubmitResult> {
        let origin = intent.origin;
        if !literal_user_text {
            if let Some(directive) = parse_session_directive(&payload) {
                // Directive path: PROBE-and-resume a dead child before dispatching
                // (a directive may have side effects → never blindly retried). The
                // turn path below uses the race-free reactive shape instead.
                self.ensure_session_live(session_id, chat).await?;
                let replies = self
                    .dispatch_directive(chat, session_id, directive, origin)
                    .await?;
                return Ok(SubmitResult::Directive(replies));
            }
        }

        // Resume-by-sid (deepest rung): a session ABSENT from the live map —
        // evicted for capacity, dropped by a daemon restart whose rebuild failed,
        // or stopped — is cold-resumed from meta.json here, so the turn revives
        // it exactly as the in-map dead-child case below does (and symmetric with
        // the web turn / MCP dispatch, which funnel through this same core). Err
        // (→ caller) for a genuinely unknown sid; a no-op when already in the map.
        // One sid, one body: a session whose body from before a restart is
        // still running is not driveable yet — the text queues behind it.
        if let Err(err) = self.cold_resume_absent_sid(session_id, chat).await {
            if is_body_detached_error(&err) {
                let (receipt, id) = self.queue_behind_detached_body(
                    session_id,
                    &payload,
                    chat,
                    literal_user_text,
                    intent,
                    None,
                )?;
                return Ok(SubmitResult::Queued { receipt, id });
            }
            return Err(undelivered_after_resume_failure(session_id, err));
        }
        // v0.8.24 F5 — if the child is not live (starting/resuming/dead),
        // enqueue the user text (FIFO, file-backed) and revive; drain after
        // live so turns are not lost. Gateway remains the sole turns writer
        // (drain re-enters submit_resolved once live). Callers get the real
        // drained turn id when resume+submit succeeds.
        //
        // The same FIFO also holds lines that queued earlier and are still
        // undelivered — behind a body from before a restart whose session
        // then failed to come back. Every path that brings a session back
        // ends here before the new line is submitted, so a backlog always
        // goes out first and in order (docs-local issue #211).
        let not_live = match self.sessions.get(session_id) {
            Some(s) => !s.adapter.thread_is_live(&s.thread),
            None => {
                return Err(anyhow!("current session missing: {session_id}"));
            }
        };
        let (project, channel) = {
            let s = self
                .sessions
                .get(session_id)
                .ok_or_else(|| anyhow!("current session missing: {session_id}"))?;
            (s.project.clone(), chat.channel.clone())
        };
        let cwd = self
            .projects
            .get(&project)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project for pending turn: {project}"))?;
        let backlog = crate::pending_turns::pending_turn_count(&cwd, session_id) > 0;
        if not_live || backlog {
            if let Some(s) = self.sessions.get(session_id) {
                if let Ok(mut target) = s.reply_to.lock() {
                    *target = chat.clone();
                }
            }
            // No request identity on this path by construction: it is the
            // IM / web / notifier submit, and it drains within this same call —
            // the line never outlives it the way a detached-body queue does.
            crate::pending_turns::enqueue_pending_turn(
                &cwd,
                session_id,
                payload.clone(),
                Some(channel),
                literal_user_text,
                intent.pending(),
                None,
            )?;
            if not_live {
                if let Err(err) = self.resume_dead_session(session_id).await {
                    // Not delivered: take this line back so "send it again"
                    // cannot deliver it twice. An older backlog stays queued.
                    if let Err(error) =
                        crate::pending_turns::withdraw_last_pending_turn(&cwd, session_id, &payload)
                    {
                        tracing::warn!(sid = %session_id, %error, "pending_turns: could not withdraw an undelivered line");
                    }
                    return Err(undelivered_after_resume_failure(session_id, err));
                }
            }
            let drained_ids = self.drain_and_dispatch_pending_turns(session_id).await;
            let id = drained_ids
                .into_iter()
                .last()
                .unwrap_or_else(|| format!("pending-drain:{session_id}"));
            return Ok(SubmitResult::Turn {
                id,
                // Answers stream via the pump after drain re-submits.
                drained: Vec::new(),
            });
        }

        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("current session missing: {session_id}"))?;
        // v0.8.19 `/status` — a real Turn is now in flight: stamp its start (the
        // pump clears it on `TurnCompleted`). A same-turn Inject preserves the
        // original timestamp; resetting it here made any long-running turn look
        // newly started whenever another message arrived. Directives never
        // reach here, so a `/model` switch is not counted as a working turn.
        // v0.9 T5 — if a prior turn was still in flight this is a mid-turn
        // steer; otherwise clear the steered flag for a fresh turn.
        let was_in_flight = session_turn_in_flight(session);
        // Replies for this turn go back to whoever sent it — unless it is an
        // internal line arriving mid-turn, which is booked by disposition
        // after the submit below (#242).
        if addresses_before_submit(origin, was_in_flight) {
            if let Ok(mut target) = session.reply_to.lock() {
                *target = chat.clone();
            }
        }
        let prior_steered = session.steered_this_turn.load(Ordering::SeqCst);
        let requested_routing = intent.routing;
        let provisional_inject = was_in_flight && requested_routing == TurnRouting::Inject;
        if !was_in_flight {
            session.steered_this_turn.store(false, Ordering::SeqCst);
            if let Ok(mut started) = session.turn_started_at.lock() {
                *started = Some(Instant::now());
            }
        } else if provisional_inject {
            // Mark before awaiting the vendor acknowledgement: the active turn
            // may complete immediately after accepting an interjection. An
            // adapter that reports an actual Queue below rolls this provisional
            // bit back while the original turn is still active.
            session.steered_this_turn.store(true, Ordering::SeqCst);
        }
        // 👀 ack: add the transient "received, processing" reaction on the
        // inbound IM message the moment this turn is dispatched, filling the
        // silent time-to-first-token gap. IM-only (`web` has its own UI and no
        // inbound message_id → skip); needs a non-empty message_id. Record the
        // pending msg_id on the session so the event pump can clear it (emit
        // `Reaction{on:false}`) the instant the turn's first event appears.
        // Fire-and-forget: a reaction never affects turn submission.
        if chat.channel != "web" && !message_id.is_empty() {
            if let Ok(mut pending) = session.pending_reaction.lock() {
                *pending = Some(message_id.to_string());
            }
            self.emit_user_signal(GatewayEvent {
                interim: false,
                id: format!("gateway-reaction-add-{session_id}-{message_id}"),
                channel: chat.channel.clone(),
                chat_id: chat.chat_id.clone(),
                thread_ts: chat.thread.clone(),
                content: String::new(),
                kind: GatewayEventKind::Reaction {
                    message_id: message_id.to_string(),
                    on: true,
                },
                attachments: Vec::new(),
                options: Vec::new(),
                status: None,
                sid: Some(session_id.to_string()),
                slug: Some(session.project.clone()),
            });
        }
        let start_visible_events = session.visible_events.load(Ordering::SeqCst);
        // v0.8.8 bug-fix — keep the user's prompt so it can be mirrored into
        // turns.jsonl after a successful submit (the pump records only the
        // assistant side, so without this the user's message is lost on a
        // history reseed / session switch).
        let user_text = payload.clone();
        // The session is about to do work under THIS daemon for the first
        // time — rebuild its tool face before the turn rather than discover
        // it is gone from the agent's failed tool call.
        self.prime_tool_surface(session_id).await;
        // Submit with reactive resume-and-retry: a turn is idempotent on a
        // `ThreadDied` (the child exited before the line was delivered), so on
        // that signal resume-by-sid and retry EXACTLY once — closing the
        // probe→send race a pre-check can't. Any other error (a real rejection /
        // timeout) is surfaced as-is, never retried. Each attempt re-borrows the
        // session so the retry sees the resumed thread/adapter.
        let submit_wait = gateway_submit_timeout_duration();
        let mut attempt: u8 = 0;
        let submitted = loop {
            attempt += 1;
            let outcome = {
                let session = self
                    .sessions
                    .get(session_id)
                    .ok_or_else(|| anyhow!("current session missing: {session_id}"))?;
                tokio::time::timeout(
                    submit_wait,
                    session.adapter.submit_turn_routed(
                        &session.thread,
                        TurnInput::UserText(payload.clone()),
                        requested_routing,
                    ),
                )
                .await
            };
            match outcome {
                Err(_) => {
                    break Err(anyhow!(
                        "submit timed out after {submit_wait:?} for {session_id}"
                    ));
                }
                Ok(Ok(submitted)) => break Ok(submitted),
                Ok(Err(HarnessError::ThreadDied(_))) if attempt == 1 => {
                    if let Err(error) = self.resume_dead_session(session_id).await {
                        break Err(error);
                    }
                    continue;
                }
                Ok(Err(error)) => break Err(error.into()),
            }
        };
        let mut submitted = match submitted {
            Ok(submitted) => submitted,
            Err(error) => {
                if provisional_inject {
                    if let Some(session) = self.sessions.get(session_id) {
                        let still_active = session
                            .turn_started_at
                            .lock()
                            .map(|started| started.is_some())
                            .unwrap_or(false);
                        if still_active {
                            session
                                .steered_this_turn
                                .store(prior_steered, Ordering::SeqCst);
                        }
                    }
                }
                return Err(error);
            }
        };
        // Re-fetch the session (a retry may have swapped its thread/adapter) for
        // the post-submit mirror + sink-less drain.
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("current session missing: {session_id}"))?;
        if submitted.disposition == TurnDisposition::Started {
            // Adapter truth wins over the pre-submit Gateway marker. A dead
            // mid-turn session can retain a stale Some until reactive resume;
            // once the retried adapter starts a NEW vendor turn, reset both its
            // elapsed clock and turn-scoped steer state unconditionally.
            if let Ok(mut started) = session.turn_started_at.lock() {
                *started = Some(Instant::now());
            }
            session.steered_this_turn.store(false, Ordering::SeqCst);
        } else if provisional_inject && submitted.disposition == TurnDisposition::Queued {
            let still_active = session
                .turn_started_at
                .lock()
                .map(|started| started.is_some())
                .unwrap_or(false);
            if still_active {
                session
                    .steered_this_turn
                    .store(prior_steered, Ordering::SeqCst);
            }
        }
        let turn_id = submitted.turn_id.clone();
        address_submission(session, &turn_id.0, origin, submitted.disposition, chat);
        self.mirror_user_turn(session, &user_text, &submitted.input_id);
        // the ACP runtime's native interjection path may hold its TurnCompleted boundary
        // until the accepted input is registered above. Release only after
        // origin and transcript bookkeeping are visible.
        submitted.release_completion();
        let drained = self
            .after_turn_submitted(
                session,
                start_visible_events,
                &turn_id.0,
                &user_text,
                submitted.disposition,
            )
            .await?;
        Ok(SubmitResult::Turn {
            id: turn_id.0,
            drained,
        })
    }

    /// Interpret a session directive through the owning adapter, then render
    /// the [`DirectiveOutcome`] back into outbound replies (v0.8.5 D1).
    async fn dispatch_directive(
        &self,
        chat: &ChatKey,
        session_id: &str,
        directive: Directive,
        origin: TurnOrigin,
    ) -> Result<Vec<String>> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| anyhow!("current session missing: {session_id}"))?;
        if addresses_before_submit(origin, session_turn_in_flight(session)) {
            if let Ok(mut target) = session.reply_to.lock() {
                *target = chat.clone();
            }
        }
        let start_visible_events = session.visible_events.load(Ordering::SeqCst);
        let submit_wait = gateway_submit_timeout_duration();
        // Keep a copy so a `NeedsChoice` can re-enter with the same directive
        // once the user picks.
        let original = directive.clone();
        let outcome = tokio::time::timeout(
            submit_wait,
            session.adapter.handle_directive(&session.thread, directive),
        )
        .await
        .map_err(|_| anyhow!("directive timed out after {submit_wait:?} for {session_id}"))??;
        match outcome {
            DirectiveOutcome::Turn(turn_id) => {
                // A directive that resolves to a turn was submitted by the
                // adapter itself (`/model` re-prompt, acp steer): it is
                // running, not queued. The turn body is the adapter's own
                // re-prompt, not user text, so the progress row carries no
                // excerpt rather than a fabricated one.
                address_submission(session, &turn_id.0, origin, TurnDisposition::Started, chat);
                self.after_turn_submitted(
                    session,
                    start_visible_events,
                    &turn_id.0,
                    "",
                    TurnDisposition::Started,
                )
                .await
            }
            DirectiveOutcome::Done { receipt } => {
                // Persist a successful model / effort switch so a resume /
                // restart replays it (the vendor owns the verdict; a rejection
                // never reaches `Done`). This is the choke point the IM leg and
                // the web-typed `/model` leg both funnel through.
                self.persist_directive_tuning(session_id, &original)?;
                Ok(vec![receipt])
            }
            DirectiveOutcome::Rejected { reason } => Ok(vec![reason]),
            DirectiveOutcome::Redirect { hint } => Ok(vec![hint]),
            DirectiveOutcome::NeedsChoice(prompt) => {
                self.offer_choice(chat, session_id, prompt, original).await
            }
        }
    }

    /// Open the session's file-backed BUSY window: append one
    /// `chat_turn_user_prompt` row for the turn just submitted.
    ///
    /// Every reader that answers "what is this session doing right now" from
    /// OUTSIDE the daemon process — MCP `agent_read` / `agent_read`, the
    /// web session list, the CLI — classifies `progress.jsonl`, not the pump's
    /// in-memory liveness. A paneless session used to mirror only the END of a
    /// turn, so from submit until completion its newest row stayed the PREVIOUS
    /// turn's `chat_turn_completed` — an idle boundary. A parent polling its
    /// child therefore read `idle` seconds after dispatching work, and a
    /// `agent_read(tail)` on that verdict returned the previous turn's
    /// answer as if it were the new one.
    ///
    /// This is the one choke point every submission funnels through (IM text,
    /// web chat, MCP `agent`, adapter-driven directive turns), so a
    /// new entry point inherits the fix instead of needing its own. Written for
    /// EVERY disposition: `Queued` means the work is outstanding behind a
    /// running turn, which is busy, not idle. Terminal sessions write this row
    /// from their own `UserPromptSubmit` hook — gate on protocol so they do not
    /// get it twice.
    fn open_turn_progress_window(
        &self,
        session: &GatewaySession,
        turn_id: &str,
        prompt_excerpt: &str,
    ) {
        if session.protocol.is_terminal() {
            return;
        }
        let Some(paths) = self.project_paths.as_ref() else {
            return;
        };
        let path = paths.progress_jsonl(&session.project);
        let event = patele_core::progress::build_chat_turn_user_prompt_event(
            &session.role,
            &session.id,
            turn_id,
            prompt_excerpt,
        );
        if let Err(err) = patele_core::progress::append_event(&path, &event) {
            tracing::warn!(
                session = %session.id,
                error = %err,
                "patele-im: failed to append chat_turn_user_prompt progress event"
            );
        }
    }

    /// Wire a freshly-submitted turn into the async pump (production) or
    /// drain its first answer synchronously (sink-less unit tests). Shared
    /// by the plain-text submit path and the directive `Turn` outcome.
    async fn after_turn_submitted(
        &self,
        session: &GatewaySession,
        start_visible_events: u64,
        turn_id: &str,
        prompt_excerpt: &str,
        disposition: TurnDisposition,
    ) -> Result<Vec<String>> {
        self.open_turn_progress_window(session, turn_id, prompt_excerpt);
        if self.event_sink.is_some() {
            // v0.8.x (concurrency review §4.1 P2) — the turn-timeout watchdog
            // used to be a detached `tokio::spawn`ed task PER TURN
            // (`spawn_turn_timeout_watchdog`). It is now folded into the
            // session's own (already-running, one-per-session) event pump: arm
            // the pump's watchdog by recording this turn's id + the
            // `visible_events` snapshot at submission time, and the pump's own
            // `tokio::select!` loop does the idle-polling + one-shot warn
            // (`emit_turn_stall_warning`) that `spawn_turn_timeout_watchdog`
            // used to do standalone. Skip arming entirely when the window is
            // disabled (`0` = off) — matches the old early return.
            //
            // A QUEUED submission is NOT in flight: an adapter without a native
            // interjection channel (pi / pi ACP) parks it behind the
            // active vendor turn, and it may legitimately sit there for as long
            // as that turn runs. Arming here would blame the queued turn for
            // its predecessor's silence and tell the user a turn "went silent"
            // when it has not started — the same reason `turn_started_at` is
            // only stamped for `Started`. The pump arms it instead when its
            // canonical `TurnStarted` proves it really began.
            if !gateway_turn_timeout_duration().is_zero() && disposition != TurnDisposition::Queued
            {
                if let Ok(mut watch) = session.watched_turn.lock() {
                    *watch = Some((turn_id.to_string(), start_visible_events));
                }
            }
            Ok(Vec::new())
        } else {
            let mut replies = Vec::new();
            let mut events = session.adapter.events(&session.thread);
            let wait = self.reply_wait;
            while let Ok(Some(evt)) = tokio::time::timeout(wait, events.next()).await {
                if let Some(text) = event_text(&evt) {
                    replies.push(text);
                    break;
                }
            }
            if replies.is_empty() {
                replies.push(format!("submitted turn {turn_id}"));
            }
            Ok(replies)
        }
    }

    /// Register an adapter `NeedsChoice` as the session's pending interaction
    /// and deliver the prompt: inline buttons via the async sink, or a
    /// numbered-text fallback on the sink-less path (v0.8.5 D3/D4).
    async fn offer_choice(
        &self,
        chat: &ChatKey,
        session_id: &str,
        prompt: ChoicePrompt,
        original: Directive,
    ) -> Result<Vec<String>> {
        let key = pending_key(chat, session_id);
        let expires_at = Instant::now() + gateway_pending_ttl();
        // Single-flight: a new prompt for the same (chat, session) evicts the
        // old one. (W2 resolves an evicted External origin with
        // deny-with-reason; a Directive origin is simply dropped.)
        let _evicted = self.pending.lock().await.register(
            key,
            prompt.clone(),
            InteractionOrigin::Directive {
                session_id: session_id.to_string(),
                directive: original,
            },
            expires_at,
        );
        let body = render_choice_text(&prompt);
        if let Some(tx) = self.event_sink.clone() {
            let _ = tx.send(GatewayEvent {
                interim: false,
                id: format!("gateway-choice-{session_id}-{}", prompt.token),
                channel: chat.channel.clone(),
                chat_id: chat.chat_id.clone(),
                thread_ts: chat.thread.clone(),
                content: body,
                kind: GatewayEventKind::Answer,
                attachments: Vec::new(),
                options: to_message_options(&prompt),
                status: None,
                sid: Some(session_id.to_string()),
                slug: self.sessions.get(session_id).map(|s| s.project.clone()),
            });
            Ok(Vec::new())
        } else {
            // Sink-less (unit test) path: deliver the numbered-text form; the
            // pending registry still holds the prompt for selection resolve.
            Ok(vec![body])
        }
    }

    /// Resolve an inbound option click (`"{token}:{idx}"`) by TOKEN, scanning
    /// the whole registry (v0.8.5 D3 + D6). Token-global so the one path
    /// resolves both origins: a Directive prompt (registered under
    /// `pending_key(chat, session)`) and a D6 External prompt (registered by
    /// the mcp.sock handler under the token itself, with no gateway session).
    /// The callback `data` (`"{token}:{idx}"`) carries the token + positional
    /// index; the real option id is reverse-resolved from the taken prompt and
    /// never leaves the gateway.
    async fn resolve_selection(&self, chat: &ChatKey, data: &str) -> Result<Vec<String>> {
        let Some((token, idx)) = split_callback(data) else {
            return Ok(vec!["invalid selection".to_string()]);
        };
        let taken = {
            let mut pend = self.pending.lock().await;
            // (v0.8.5 S2) Lapse any prompt past its TTL before resolving, so a
            // late click on an expired choice reads as absent ("expired")
            // instead of re-entering dispatch. Dropping a lapsed External
            // entry's oneshot also unblocks its waiting hook (deny) — matching
            // that path's own tokio timeout.
            pend.drain_expired(Instant::now());
            pend.take_by_token(&token)
        };
        let Some(p) = taken else {
            return Ok(vec!["this choice has expired".to_string()]);
        };
        let Some(opt) = p.prompt.options.get(idx) else {
            return Ok(vec!["invalid choice".to_string()]);
        };
        let selection = ChoiceSelection {
            token,
            ids: vec![opt.id.clone()],
            free_text: None,
        };
        self.apply_pending(chat, p, selection).await
    }

    /// Ask about a session's patele tool face the FIRST time it is activated
    /// under this daemon — once per session per daemon lifetime, then never
    /// again (the flag is on the session, which does not outlive the daemon's
    /// live map).
    ///
    /// This is the automatic half of the tool-face contract, and it exists
    /// because the manual half cannot serve the sessions that need it most: a
    /// child session is driven by its PARENT agent, so there is nobody to type
    /// `/mcp` into it, and a child whose MCP client died is not visibly broken
    /// — it works normally right up until it tries to delegate.
    ///
    /// What it can DO about a dead one is state it. No vendor reapplies its MCP
    /// config to a live session (see [`patele_harness::ToolSurfaceRebuild`]), so
    /// the adapter answers with what WOULD restore the face and this probe logs
    /// that next to [`Self::assert_principal_reached_the_session`] — together,
    /// the diagnostic pair for "this session's tools are not its own".
    ///
    /// "First activation" rather than "endpoint came back" on purpose. Which
    /// children predate the current endpoint is not knowable from the gateway
    /// (a satellite may hold one across a main-daemon restart; a local one can
    /// start in the seconds before the web bind is listening), and a blanket
    /// broadcast at daemon start would probe every healthy client for nothing.
    /// Asking at the moment the session first does work costs one adapter call,
    /// at the point where a stale tool face is about to matter.
    ///
    /// Never fails a turn: an answer that errors or times out is logged and
    /// the turn proceeds — a session with a doubtful tool face is still a
    /// session that can answer.
    async fn prime_tool_surface(&self, session_id: &str) {
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        if session.tool_face_primed.swap(true, Ordering::SeqCst) {
            return;
        }
        let adapter = Arc::clone(&session.adapter);
        let thread = session.thread.clone();
        let sid = session_id.to_string();
        match tokio::time::timeout(
            TOOL_FACE_PRIME_TIMEOUT,
            adapter.rebuild_tool_surface(&thread),
        )
        .await
        {
            Ok(Ok(patele_harness::ToolSurfaceRebuild::RespawnRequired { reason })) => {
                tracing::debug!(session = %sid, %reason, "patele-im: tool face cannot be rebuilt in place");
            }
            Ok(Err(err)) => {
                tracing::warn!(session = %sid, error = %err, "patele-im: tool-face probe failed; the turn proceeds");
            }
            Err(_) => {
                tracing::warn!(session = %sid, "patele-im: tool-face probe timed out; the turn proceeds");
            }
        }
        self.assert_principal_reached_the_session(&sid);
    }

    /// Did the session actually CALL with the credential patele minted for it?
    ///
    /// By first activation a healthy session has already spent its principal on
    /// `initialize` + `tools/list`, so a principal with no recorded use means
    /// the tool face it is holding authenticated as somebody else — in
    /// practice a same-named `patele` entry from the host's global vendor
    /// config. Nothing about the session looks broken when that happens: the
    /// tools work, and only the consequences are visible (children mount as
    /// roots, project scope is not the session's own, completion
    /// notifications have nowhere to go).
    ///
    /// **This is a measurement, not a belt-and-braces check.** The override a
    /// managed session relies on is only ENFORCED where the vendor gives patele
    /// a lever for it (Pi `--strict-mcp-config`; the legacy harness's per-thread
    /// `config.mcp_servers`). On the ACP path no such lever exists, so the
    /// daemon wins server-side instead: `/mcp` re-binds a loopback caller to
    /// the managed session whose process subtree it belongs to
    /// (`patele_harness::execution::vendor_pids`), and a successful provenance
    /// attach records first use exactly like a presented credential. What is
    /// verified here is therefore the UNION of both paths — a warning means
    /// neither the minted credential nor provenance ever reached the session
    /// (a non-linux daemon host, or a vendor whose MCP client never dialed
    /// in). See `patele_harness::execution::mcp_config`'s module doc for the
    /// per-dialect evidence.
    ///
    /// Loud, never fatal: a warn plus the same `SessionLifecycle` signal family
    /// eviction uses ([`Self::emit_session_evicted`]), so the condition shows up
    /// on the web event stream instead of only in a log nobody tails. It stays
    /// broadcast-only (IM has no `SessionLifecycle` representation), so a
    /// degraded identity never turns into chat noise in the parent's thread. A
    /// session with a doubtful identity is still a session that can answer, and
    /// a spawn is never failed on a diagnostic.
    ///
    /// Not yet durable: a `progress.jsonl` twin needs a new kind in
    /// `harness/progress_bridge`, the schema's single authority, which this
    /// change deliberately does not touch.
    fn assert_principal_reached_the_session(&self, sid: &str) {
        if self.principals.was_used(sid) {
            return;
        }
        let (slug, vendor) = match self.sessions.get(sid) {
            Some(session) => (session.project.clone(), session.vendor),
            // Gone from the live map between the probe and here: still worth
            // saying, just without the coordinates.
            None => (String::new(), AgentVendor::Pi),
        };
        tracing::warn!(
            session = %sid,
            %slug,
            vendor = %vendor_str(vendor),
            "patele-im: session never authenticated with its own principal — its patele tools are riding another identity (children will mount as roots and its project scope is not its own); neither the credential patele handed this session nor `/mcp` process provenance ever reached it (vendor kept a same-named `patele` entry AND the peer could not be resolved to this session's process tree — non-linux daemon host, or its MCP client never dialed in)"
        );
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!("principal-unused-{sid}"),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: format!(
                "{sid}: patele tools are running as this machine, not as this session"
            ),
            kind: GatewayEventKind::SessionLifecycle {
                state: "identity_degraded".to_string(),
                reason: format!(
                    "the {} session never presented its own principal: its vendor served the patele tool face from its global config, so children mount as roots and its project scope is not its own",
                    vendor_str(vendor)
                ),
            },
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: (!slug.is_empty()).then_some(slug),
        });
    }

    /// `/mcp` — ask about the current session's patele TOOL FACE.
    ///
    /// The outbound twin of the pump's inbound re-attach: patele reaches into a
    /// session through its event stream, and the session reaches back through
    /// its own MCP client aimed at daemon `POST /mcp`. Restarting the daemon
    /// kills that client, and no vendor retries a failed MCP server on its own,
    /// so a live session can sit there fully functional with no patele tools.
    ///
    /// Unlike the inbound half, this one cannot be repaired in place: no vendor
    /// reapplies its MCP config to a live session, and the one that looked like
    /// it could (pi stream-json's `mcp_reconnect`) was measured swapping the
    /// session's own principal for the machine credential. So the receipt names
    /// what WOULD restore the face — normally `/new` — instead of pretending to
    /// have done it. See [`patele_harness::ToolSurfaceRebuild`].
    async fn rebuild_tool_surface(&self, chat: &ChatKey) -> Result<String> {
        let Some(session_id) = self.current_session.get(chat) else {
            return Ok("当前没有会话可重连;先 /new 或 /use <sid>".to_string());
        };
        let Some(session) = self.sessions.get(&session_id) else {
            return Ok(format!(
                "会话 {session_id} 不在活跃列表里;/sessions 查看现有会话"
            ));
        };
        let adapter = Arc::clone(&session.adapter);
        let thread = session.thread.clone();
        match adapter.rebuild_tool_surface(&thread).await {
            Ok(patele_harness::ToolSurfaceRebuild::RespawnRequired { reason }) => {
                Ok(format!("🔌 {session_id} 无法原地重连:{reason}"))
            }
            Err(err) => Ok(format!("🔌 {session_id} 查询工具面失败:{err}")),
        }
    }

    /// Resolve a numeric short-reply (1-based) against the current session's
    /// pending choice (v0.8.5 D3).
    async fn resolve_numeric(&self, chat: &ChatKey, n: usize) -> Result<Vec<String>> {
        let Some(session_id) = self.current_session.get(chat) else {
            return Ok(vec!["no choice to answer".to_string()]);
        };
        let key = pending_key(chat, &session_id);
        let mut pend = self.pending.lock().await;
        // (v0.8.5 S2) Drop lapsed prompts first: a number typed after the TTL
        // is ordinary text for the agent, not a stale choice re-entry.
        pend.drain_expired(Instant::now());
        let (token, id) = {
            let Some(prompt) = pend.prompt_for(&key) else {
                return Ok(vec!["no choice to answer".to_string()]);
            };
            let Some(idx) = n.checked_sub(1) else {
                return Ok(vec!["invalid choice".to_string()]);
            };
            match prompt.options.get(idx) {
                Some(opt) => (prompt.token.clone(), opt.id.clone()),
                None => return Ok(vec![format!("please reply 1–{}", prompt.options.len())]),
            }
        };
        let p = pend.take(&key).expect("pending present under lock");
        drop(pend);
        let selection = ChoiceSelection {
            token,
            ids: vec![id],
            free_text: None,
        };
        self.apply_pending(chat, p, selection).await
    }

    /// Dispatch a resolved selection per the pending interaction's origin
    /// (v0.8.5). Directive origin re-enters `handle_directive` with the
    /// choice; External origin (D6, W2) delivers over the oneshot.
    async fn apply_pending(
        &self,
        chat: &ChatKey,
        pending: crate::pending::PendingInteraction,
        selection: ChoiceSelection,
    ) -> Result<Vec<String>> {
        match pending.origin {
            InteractionOrigin::Directive {
                session_id,
                mut directive,
            } => {
                directive.choice = Some(selection);
                self.dispatch_directive(chat, &session_id, directive, TurnOrigin::User)
                    .await
            }
            InteractionOrigin::External { reply } => {
                let _ = reply.send(selection);
                Ok(Vec::new())
            }
        }
    }

    /// True when the current session has an outstanding pending choice.
    async fn has_pending_for_current(&self, chat: &ChatKey) -> bool {
        let Some(session_id) = self.current_session.get(chat) else {
            return false;
        };
        let key = pending_key(chat, &session_id);
        let mut pend = self.pending.lock().await;
        // (v0.8.5 S2) A lapsed prompt no longer counts as pending, so a bare
        // number after the TTL falls through to ordinary agent text.
        pend.drain_expired(Instant::now());
        pend.has(&key)
    }

    /// The chat's working project — **always one this principal may see**, or
    /// `None` when it may see none.
    ///
    /// The fallback used to be the daemon's `default_project`, unconditionally.
    /// That was the widest cross-user hole in the IM path: a tenant's bot (or
    /// any unnamed chat) that had never `/cd`'d anywhere silently inherited the
    /// OWNER's default project on its very first message — and the implicit
    /// first-message spawn then started an agent, `--dangerously-skip-permissions`,
    /// inside the owner's working tree. `/cd` was gated all along; the implicit
    /// fallback was not, so the gate simply never ran for the common path.
    ///
    /// Resolution stays inside the principal's own view: the `/cd`-selected
    /// project when still visible, else the daemon default when visible (the
    /// single-user case, unchanged), else its first visible project.
    fn current_project_for(&self, chat: &ChatKey) -> Option<String> {
        let visible = self.visible_project_slugs(chat);
        let visible_has = |slug: &str| visible.iter().any(|v| v == slug);
        if let Some(cur) = self.current_project.get(chat) {
            if visible_has(&cur) {
                return Some(cur);
            }
        }
        if visible_has(&self.default_project) {
            return Some(self.default_project.clone());
        }
        let mut rest = visible;
        rest.sort();
        rest.into_iter().next()
    }

    /// Display form of [`Self::current_project_for`] — a principal with no
    /// visible project reads as `(无项目)` rather than borrowing someone else's
    /// slug for the banner.
    fn current_project_label(&self, chat: &ChatKey) -> String {
        self.current_project_for(chat)
            .unwrap_or_else(|| "(无项目)".to_string())
    }

    /// The project a spawn must land in, or a directed error. Guests and
    /// tenants with nothing of their own get an actionable refusal instead of
    /// the owner's default project.
    fn require_current_project(&self, chat: &ChatKey) -> Result<String> {
        self.current_project_for(chat).ok_or_else(|| {
            if matches!(self.principal(chat), Principal::Guest(_)) {
                anyhow!(
                    "这个 chat 还没有绑定到 patele —— 把它加入 bot 的允许列表(web 设置 → 接入 → 捕获 chat id),或让 owner 建一个用户给你"
                )
            } else {
                anyhow!("你还没有可用的项目 —— 用 /newproject <slug> <path> 建一个")
            }
        })
    }

    /// Session access scope — visibility (`/sessions`) AND addressing
    /// (`/use` / `/stop`).
    ///
    /// v0.8.18 柱2 (multi-user soft-partition 档0) — **OWN + one's OWN web
    /// console pool**: a chat reaches the sessions it OWNS, plus the sessions
    /// created by the web console OF THE SAME IDENTITY (the admin's
    /// `user:web-api`; a tenant's `user:<tenant>`) — the common single-user flow
    /// is "create it on web, drive it from your phone". IM-created sessions stay
    /// PRIVATE to their chat: two distinct telegram `chat_id`s never see each
    /// other's IM-created sessions.
    ///
    /// The pre-0.8.18 leaks are still gone: a `web` QUERIER never sees IM
    /// sessions (they are not in the `user:` pool), and the same-current-project
    /// leak (the v0.8.13 cross-frontend-by-project sharing) is removed. Reply
    /// routing is unaffected (per-turn submitter via `reply_to`). HONEST SCOPE:
    /// soft (UX) isolation under one OS uid, NOT a security boundary.
    ///
    /// v0.8.20 — a PER-TENANT IM bot (channel `"<platform>@<tenant>"`) and that
    /// tenant's web console are ONE identity (`user:<tenant>`, via
    /// `canonical_owner`): the bot sees + drives the tenant's WEB-created sessions
    /// AND its own, and the tenant's web sees the bot's — CONVERGED. It inherits
    /// no other pool (other tenants + the admin pool stay hidden).
    ///
    /// Cross-user fix (2026-07-28) — the pool leg is no longer a blanket "any `user:*` owner": with
    /// per-user web tokens that handed the admin's global IM bot every tenant's
    /// sessions (and every tenant's console every other tenant's). It now routes
    /// through [`patele_core::identity::can_see_session_owner`], the session twin
    /// of the project ACL — one policy, both frontends.
    ///
    /// Project inheritance (2026-07-30) — the LIVE gate reads the same rule as
    /// its stopped twin ([`Self::chat_can_access_sid`]) via
    /// [`Self::project_owner_visible_with`]: project 是归属单元, session 继承,
    /// so a tenant-owned project's principal decides regardless of the owner
    /// stamped on the session. It used to read `session.owner` raw, so a tenant
    /// whose children carried the caller's admin pool saw them when they were
    /// STOPPED and not when they were LIVE — while its web team page (gated at
    /// project level) showed them either way. Two frontends, two answers.
    fn chat_can_access(&self, chat: &ChatKey, session: &GatewaySession) -> bool {
        self.chat_can_access_with(chat, session, &mut ProjectPrincipalMemo::new())
    }

    /// [`Self::chat_can_access`] with a caller-supplied per-pass memo, for the
    /// filters that run it over EVERY live session (`/status`, `/sessions`, the
    /// switch pickers, the route scrub). Resolving the project principal costs
    /// a `state.json` read, so a 30-session fleet would otherwise pay 30
    /// identical reads per render; the memo makes it one per DISTINCT slug.
    fn chat_can_access_with(
        &self,
        chat: &ChatKey,
        session: &GatewaySession,
        memo: &mut ProjectPrincipalMemo,
    ) -> bool {
        self.project_owner_visible_with(chat, &session.project, &session.owner.identity(), memo)
    }

    /// [`Self::chat_can_access`] for a BARE sid, live or stopped: the live map
    /// first (O(1)), else the on-disk `meta.json`'s owner — the same two-rung
    /// ladder [`Self::project_slug_for_sid`] and the scheduled-entry gate walk.
    /// One gate for every sid-addressed command that must also reach history
    /// sessions (`/rename` today), so "stopped" never becomes an ACL hole:
    /// an unknown sid and a foreign one are indistinguishable (`false`).
    fn chat_can_access_sid(&self, chat: &ChatKey, sid: &str) -> bool {
        if let Some(session) = self.sessions.get(sid) {
            return self.chat_can_access(chat, session);
        }
        self.find_meta_for_sid(sid)
            .map(|(slug, _dir, meta)| self.project_session_owner_visible(chat, &slug, &meta.owner))
            .unwrap_or(false)
    }

    /// v0.8.20 F2 — the pure visibility rule, expressed on the canonical owner
    /// IDENTITY string so it is unit-testable without a full
    /// [`GatewaySession`], and identical for a live session and a persisted
    /// `meta.owner`. A chat sees a session owned by `owner_identity` iff (a) it
    /// owns it, or (b) the session sits in the WEB-CONSOLE pool of the SAME
    /// identity (the admin's `user:web-api`, or a tenant's `user:<tenant>`).
    /// Another identity's console — and any other IM chat — stays hidden.
    ///
    /// We MUST compare on the identity string, not by reconstructing a `ChatKey`
    /// via `from_identity` and using `==`: `ChatKey` equality includes `user_id`,
    /// but `identity()` drops it and `from_identity` forces `user_id = chat_id`,
    /// so a round-trip loses the real `user_id`. For a non-tenant IM bot (whose
    /// `canonical_owner` keeps the sender's `user_id`), that round-trip would
    /// wrongly deny the legitimate owner. Comparing the user_id-free identity
    /// strings sidesteps the lossy round-trip entirely — which is also why a
    /// session rebuilt from `meta.json` after a restart still reaches its owner.
    /// Ownership is chat-level by design ("owned by the CHAT, not a member"),
    /// and chat_id isolation is preserved (different chat_id ⇒ different
    /// identity ⇒ not visible).
    fn owner_identity_visible(&self, chat: &ChatKey, owner_identity: &str) -> bool {
        // ONE policy for both frontends: own ⊕ the web-console pool this
        // identity may see (`patele_core::identity::can_see_session_owner` —
        // the session twin of the project ACL's `can_see_owner`, keyed on the
        // same owner tags). The pool leg used to be a blanket "any `user:*`
        // owner", which predates per-user web tokens: it leaked EVERY tenant's
        // sessions into the admin's global IM bot (and into every other
        // tenant's console), so a `/sessions` list — or a `/use` on a listed
        // sid, which re-points `reply_to` — crossed users.
        let (user_id, is_admin) = self.project_acl_identity(chat);
        let viewer = canonical_owner(chat).identity();
        patele_core::identity::can_see_session_owner(&viewer, &user_id, is_admin, owner_identity)
            || patele_core::identity::operator_im_pool_sees(
                &viewer,
                self.is_named_operator_chat(chat),
                owner_identity,
            )
    }

    /// Session ownership inherits the project principal. The stored owner is
    /// only a fallback for unowned legacy projects; this keeps stopped-session
    /// ACL checks safe even when old metadata was persisted with the caller's
    /// admin identity instead of the tenant project's identity.
    fn project_session_owner_visible(
        &self,
        chat: &ChatKey,
        slug: &str,
        stored_owner: &str,
    ) -> bool {
        self.project_owner_visible_with(chat, slug, stored_owner, &mut ProjectPrincipalMemo::new())
    }

    /// The ONE session-ownership rule, shared by the live gate
    /// ([`Self::chat_can_access_with`]) and the stopped/meta gate
    /// ([`Self::project_session_owner_visible`]): a tenant-owned project's
    /// principal decides; operator-owned and unowned projects have none, so the
    /// owner stamped on the session decides instead (that fallback is what
    /// keeps two admin IM chats isolated from each other).
    fn project_owner_visible_with(
        &self,
        chat: &ChatKey,
        slug: &str,
        stored_owner: &str,
        memo: &mut ProjectPrincipalMemo,
    ) -> bool {
        match self.memoized_tenant_project_owner(memo, slug) {
            Some(project_owner) => self.owner_identity_visible(chat, project_owner),
            None => self.owner_identity_visible(chat, stored_owner),
        }
    }

    /// [`Self::tenant_project_owner`] behind a per-pass memo. Deliberately a
    /// LOCAL value threaded through one pass rather than a field on `Gateway`:
    /// an ACL cache that outlives the pass can serve stale visibility after an
    /// ownership change, and a stale ACL is worse than a `state.json` read.
    fn memoized_tenant_project_owner<'a>(
        &self,
        memo: &'a mut ProjectPrincipalMemo,
        slug: &str,
    ) -> Option<&'a str> {
        if !memo.contains_key(slug) {
            memo.insert(
                slug.to_string(),
                self.tenant_project_owner(slug).map(|o| o.identity()),
            );
        }
        memo.get(slug).and_then(Option::as_deref)
    }

    /// Resolve a frontend chat to the principal it speaks for — the ONE place
    /// an identity is decided, for both frontends.
    ///
    /// - **Operator** — the admin web console (holder of the web token) and the
    ///   chats explicitly NAMED in a global bot's credential allowlist.
    /// - **Tenant** — a per-tenant IM bot (`<platform>@<tenant>`) or a per-user
    ///   web token; both converge on `user:<tenant>`.
    /// - **Guest** — anyone else who got through a bot's transport allowlist.
    ///   Owns only what it creates; sees no project; cannot create one.
    ///
    /// The Guest arm is the fix for a fail-OPEN default: this used to return
    /// operator for every chat that was not a tenant bot, which made the
    /// transport allowlist double as the privilege grant. An OPEN bot (empty
    /// `allowed_chat_ids`, or chat's `"*"` wildcard) therefore handed full
    /// operator rights — every project, every session, spawn anywhere — to
    /// whoever found it. Privilege is now a NAME, never a side effect of
    /// reaching the door.
    fn principal(&self, chat: &ChatKey) -> Principal {
        if let Some(tid) = crate::transport::tenant_of_bot_channel(&chat.channel) {
            return Principal::Tenant(tid.to_string());
        }
        if chat.channel == "web" {
            return if chat.chat_id == patele_core::identity::ADMIN_WEB_ID {
                Principal::Operator
            } else {
                Principal::Tenant(chat.chat_id.clone())
            };
        }
        if self.is_operator_chat(chat) {
            return Principal::Operator;
        }
        Principal::Guest(canonical_owner(chat).identity())
    }

    /// Whether this IM chat speaks for the box owner.
    ///
    /// - platform bound `Named` → only the listed chats. A platform lists
    ///   whichever key it authorizes by (Telegram a numeric chat id →
    ///   `ChatKey::chat_id`; chat a sender `open_id` → `ChatKey::user_id`), so
    ///   either field may carry the name.
    /// - platform bound `Wildcard` → **nobody**. `"*"` is an explicit "I did not
    ///   name anyone", and an unnamed door must not grant the box.
    /// - platform not bound (no credentials, or the pre-configuration empty
    ///   allowlist, or an embedded/test gateway) → the legacy single-operator
    ///   assumption holds. Locking the half-configured owner out of their own
    ///   bot would be a worse failure than the exposure the daemon warns about.
    fn is_operator_chat(&self, chat: &ChatKey) -> bool {
        match self.operator_chats.get(&chat.channel) {
            Some(OperatorBinding::Named(named)) => {
                named.contains(&chat.chat_id) || named.contains(&chat.user_id)
            }
            Some(OperatorBinding::Wildcard) => false,
            None => true,
        }
    }

    /// Whether this chat is EXPLICITLY named in its global bot's operator
    /// roster — [`Self::is_operator_chat`] minus the open-mode fallback that
    /// treats an unconfigured bot's every sender as the operator. What the
    /// owner's shared IM session pool keys on: a stranger who reached an
    /// unconfigured bot must not see the owner's sessions.
    fn is_named_operator_chat(&self, chat: &ChatKey) -> bool {
        match self.operator_chats.get(&chat.channel) {
            Some(OperatorBinding::Named(named)) => {
                named.contains(&chat.chat_id) || named.contains(&chat.user_id)
            }
            _ => false,
        }
    }

    /// Bind `platform`'s operator roster from that global bot's credential
    /// allowlist, and report what the binding means so the daemon can warn.
    pub fn bind_operator_allowlist<I: IntoIterator<Item = String>>(
        &mut self,
        platform: &str,
        allowlist: I,
    ) -> OperatorBindingKind {
        let entries: Vec<String> = allowlist
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        if entries.is_empty() {
            return OperatorBindingKind::Unconfigured;
        }
        if entries.iter().any(|id| id == "*") {
            self.operator_chats
                .insert(platform.to_string(), OperatorBinding::Wildcard);
            return OperatorBindingKind::Wildcard;
        }
        match self
            .operator_chats
            .entry(platform.to_string())
            .or_insert_with(|| OperatorBinding::Named(BTreeSet::new()))
        {
            OperatorBinding::Named(named) => named.extend(entries),
            slot @ OperatorBinding::Wildcard => {
                *slot = OperatorBinding::Named(entries.into_iter().collect())
            }
        }
        OperatorBindingKind::Named
    }

    /// Map a chat to the shared core ownership identity `(user_id, is_admin)`
    /// that `patele_core::identity::can_see_owner` expects — the IM-side twin of
    /// the web [`crate::auth::Identity`], so BOTH frontends resolve visibility
    /// through ONE policy (web/IM symmetry). HONEST SCOPE: like the session ACL
    /// this is soft (UX) isolation under one OS uid, not a security boundary.
    fn project_acl_identity(&self, chat: &ChatKey) -> (String, bool) {
        match self.principal(chat) {
            Principal::Operator => (patele_core::identity::ADMIN_WEB_ID.to_string(), true),
            Principal::Tenant(id) | Principal::Guest(id) => (id, false),
        }
    }

    /// Whether `chat` may see/address a project whose persisted
    /// `ProjectState.owner` is `owner`. Delegates to the SAME core policy the web
    /// REST project ACL uses (`build_projects` / `can_see_project` →
    /// `patele_core::identity::can_see_owner`), so a tenant's IM bot sees exactly
    /// the projects its web console does: it never sees the admin's projects, and
    /// the admin never peeks into a tenant's. Fixes the IM project-visibility
    /// leak where `/projects` / the `/cd` picker showed every owner's projects.
    fn chat_can_see_project_owner(&self, chat: &ChatKey, owner: Option<&str>) -> bool {
        let (user_id, is_admin) = self.project_acl_identity(chat);
        patele_core::identity::can_see_owner(&user_id, is_admin, owner)
    }

    /// Point the chat's active session at an existing session owned by this
    /// chat in `project` (deterministic: smallest session index), returning its
    /// id. When none exists, clear the active session so the next message spawns
    /// one on demand in `project`. Backs `/cd` so the project switch is real.
    fn adopt_session_in_project(&mut self, chat: &ChatKey, project: &str) -> Option<String> {
        // A thread is one session's own tab: adopting the project's session
        // here would pull a session that already lives in another thread into
        // this one. The thread keeps its session only if that session is in
        // `project`; otherwise it is freed, so its next message starts a
        // session there — what a new thread does anyway.
        if chat.thread.is_some() || self.at_threaded_channel_level(chat) {
            let kept = self.current_session.get(chat).filter(|sid| {
                self.sessions
                    .get(sid)
                    .map(|s| s.project == project)
                    .unwrap_or_else(|| {
                        self.owned_released_metas(chat)
                            .iter()
                            .any(|(slug, meta)| slug == project && &meta.sid == sid)
                    })
            });
            if kept.is_none() {
                self.current_session.remove(chat);
            }
            return kept;
        }
        // Own = owned by the chat's CANONICAL identity (`user:<id>` for web /
        // tenant bots, the chat itself for the admin/global IM bot). Owner is the
        // synthetic `user:` channel, never the querier's delivery channel, so we
        // must canonicalize before comparing — a plain `s.owner == *chat` would
        // miss a web chat's own (`user:`-owned) sessions. See `canonical_owner`.
        let canon = canonical_owner(chat);
        let adopted = self
            .sessions
            .values()
            .filter(|s| s.owner == canon && s.project == project)
            .min_by_key(|s| session_index(&s.id))
            .map(|s| s.id.clone())
            .or_else(|| {
                // A RELEASED session of this project is just as adoptable —
                // it resumes by sid on the next message. Without this leg a
                // `/cd` (or the first `/cd` after a restart) would clear the
                // focus and silently mint a NEW session next to the one the
                // user has been talking to.
                self.owned_released_metas(chat)
                    .into_iter()
                    .filter(|(slug, _)| slug == project)
                    .min_by_key(|(_, meta)| session_index(&meta.sid))
                    .map(|(_, meta)| meta.sid)
            });
        match &adopted {
            Some(id) => {
                self.focus_session(chat, id.clone());
            }
            None => {
                self.current_session.remove(chat);
            }
        }
        adopted
    }

    fn session_by_handle(&self, chat: &ChatKey, handle: &str) -> Option<String> {
        // Own-scoped @handle resolution: match the chat's CANONICAL identity
        // (`user:<id>` for web / tenant bots), not the raw querier chat — owner
        // lives in the synthetic `user:` channel. See `canonical_owner`.
        let canon = canonical_owner(chat);
        self.sessions
            .values()
            .find(|s| s.owner == canon && s.handle == handle)
            .map(|s| s.id.clone())
            .or_else(|| {
                // A RELEASED session answers to its handle too — `@api` must
                // reach the same session it reached before the process was let
                // go (the submit core cold-resumes it). Recency-first, matching
                // the live scan's "one owner, one handle" assumption.
                self.owned_released_metas(chat)
                    .into_iter()
                    .find(|(_, meta)| meta_handle(meta) == handle)
                    .map(|(_, meta)| meta.sid)
            })
    }

    /// The RELEASED sessions this chat OWNS, recency-first — the own-only
    /// scope `@handle` addressing and `/cd` adoption work in (as opposed to the
    /// wider "can see" pool the listings use). Compared on the canonical owner
    /// IDENTITY string, the same lossless comparison
    /// [`Self::owner_identity_visible`] documents.
    fn owned_released_metas(&self, chat: &ChatKey) -> Vec<(String, SessionMeta)> {
        let canon = canonical_owner(chat).identity();
        self.released_session_metas(None)
            .into_iter()
            .filter(|(_slug, meta)| meta.owner == canon)
            .collect()
    }

    /// `/use @<role>` shorthand (v0.8.23 review §3.2-5, item 2b): resolve
    /// `role` to the sid of the chat-VISIBLE session (same rule as
    /// `/sessions`/`/status` — [`Self::chat_can_access`], i.e. own + the
    /// shared `user:` pool for the admin/web querier) with that role whose
    /// `last_active` is most recent. Ambiguity (two+ sessions share the role)
    /// is resolved SILENTLY by recency — documented in `/help`, not an error.
    /// An unmatched role returns a usage error listing the roles that ARE
    /// available to this chat, so the user can immediately retry.
    fn resolve_use_role_shorthand(&self, chat: &ChatKey, role: &str) -> Result<String> {
        let mut memo = ProjectPrincipalMemo::new();
        // Released sessions are candidates too: `/use @reviewer` must reach the
        // reviewer session whether or not patele happens to be holding its
        // process right now.
        let released: Vec<(String, SessionMeta)> = self
            .released_session_metas(None)
            .into_iter()
            .filter(|(slug, meta)| {
                self.project_owner_visible_with(chat, slug, &meta.owner, &mut memo)
            })
            .collect();
        let mut candidates: Vec<(String, String)> = self
            .sessions
            .values()
            .filter(|s| self.chat_can_access_with(chat, s, &mut memo) && s.role == role)
            .map(|s| (s.id.clone(), self.session_last_active(s)))
            .chain(
                released
                    .iter()
                    .filter(|(_, meta)| meta.role == role)
                    .map(|(_, meta)| (meta.sid.clone(), meta.last_active.clone())),
            )
            .collect();
        if candidates.is_empty() {
            let mut available: Vec<&str> = self
                .sessions
                .values()
                .filter(|s| self.chat_can_access_with(chat, s, &mut memo) && !s.role.is_empty())
                .map(|s| s.role.as_str())
                .chain(
                    released
                        .iter()
                        .filter(|(_, meta)| !meta.role.is_empty())
                        .map(|(_, meta)| meta.role.as_str()),
                )
                .collect();
            available.sort_unstable();
            available.dedup();
            return Err(if available.is_empty() {
                anyhow!("没有可按 role 匹配的会话 —— 用 /use <sid>,或先 /new 一个")
            } else {
                anyhow!(
                    "未找到 role `{role}` 的会话 —— 可用: {}",
                    available.join(", ")
                )
            });
        }
        candidates.sort_by(|(a_sid, a_active), (b_sid, b_active)| {
            b_active
                .cmp(a_active)
                .then_with(|| session_index(b_sid).cmp(&session_index(a_sid)))
        });
        Ok(candidates.remove(0).0)
    }

    fn template_by_handle(&self, chat: &ChatKey, handle: &str) -> Option<GatewayRouteTemplate> {
        self.templates
            .iter()
            .find(|t| t.channel == chat.channel && t.chat_id == chat.chat_id && t.handle == handle)
            .cloned()
    }

    fn templates_for_chat(&self, chat: &ChatKey) -> Vec<GatewayRouteTemplate> {
        self.templates
            .iter()
            .filter(|t| t.channel == chat.channel && t.chat_id == chat.chat_id)
            .cloned()
            .collect()
    }

    /// Model / effort / context for one `/sessions` row.
    ///
    /// P3 — from the owning adapter's `thread_status` for a RESIDENT session;
    /// from the session's persisted `status.json` for a RELEASED one (the same
    /// file the adapter itself falls back to), so a released row is as
    /// informative as patele can honestly make it. Statusless adapters (bg /
    /// default) report `ThreadStatus::default()` (no model / no context).
    /// Per-session failures degrade to `None` — never break the listing.
    async fn row_thread_status(
        &self,
        source: &SessionRowSource<'_>,
    ) -> Option<patele_harness::ThreadStatus> {
        match source {
            SessionRowSource::Resident(s) => (s.adapter.thread_status(&s.thread).await).ok(),
            SessionRowSource::Released(slug, meta) => self
                .projects
                .get(*slug)
                .and_then(|dir| {
                    patele_harness::execution::session_status::read_status_file(dir, &meta.sid)
                })
                .or_else(|| {
                    // No status.json (an old session, or one that never ran a
                    // priced turn): the spawn pick still beats saying nothing.
                    meta.model
                        .clone()
                        .or_else(|| meta.observed_model.clone())
                        .map(|model| patele_harness::ThreadStatus {
                            model: Some(model),
                            effort: meta.effort.clone(),
                            ..Default::default()
                        })
                }),
        }
    }

    /// The IM/web `/sessions` listing.
    ///
    /// Lists RESIDENT ∪ RELEASED sessions: a session that is not holding a
    /// vendor process right now is not gone — its transcript is on disk and
    /// the next message resumes exactly that sid — so hiding it (which is what
    /// listing only the live map did once idle release started letting go of
    /// processes) would make the fleet look like it evaporated. Released rows
    /// render from persisted facts (`meta.json` + the session's `status.json`)
    /// and carry a trailing 💤.
    async fn render_sessions(&self, chat: &ChatKey, all: bool) -> String {
        // v0.8.18 柱2 档0 — own-only: a chat lists only the sessions it owns
        // (the web-global + same-project leaks are gone). Soft per-chat isolation.
        let mut memo = ProjectPrincipalMemo::new();
        let accessible: Vec<&GatewaySession> = self
            .sessions
            .values()
            .filter(|s| self.chat_can_access_with(chat, s, &mut memo))
            .collect();
        // Web has its own GUI chrome (project picker, session list, Status page)
        // AND the chat bridge parses this reply into a structured frame, so the
        // web reply MUST stay the bare `id:project:vendor:role` rows (no banner /
        // scoping / footer — those would break `parse_sessions_reply`). The IM
        // text surface, which has no chrome, instead gets a current-project
        // banner + project scoping + an `/sessions all` footer, and compact
        // `sid vendor[.model][.effort][.window(pct%)]` rows (leading
        // `sid vendor` mirrors the switch buttons; no project slug per row —
        // the banner names it).
        let is_web = chat.channel == "web";
        // Default scope = the chat's CURRENT project; `all` (and web) lists the
        // full fleet. `elsewhere` counts accessible sessions in OTHER projects so
        // the IM footer can point at `/sessions all`.
        let cur = self.current_project_label(chat);
        let (mut visible, mut elsewhere): (Vec<&GatewaySession>, usize) = if all || is_web {
            (accessible, 0)
        } else {
            let elsewhere = accessible.iter().filter(|s| s.project != cur).count();
            let scoped = accessible
                .into_iter()
                .filter(|s| s.project == cur)
                .collect();
            (scoped, elsewhere)
        };
        // v0.8.22 P0-3 — order by recency (last_active desc), not the
        // `BTreeMap<sid, _>` iteration order (`s1,s10,s2…` string sort).
        // `last_active` is read best-effort from each session's `meta.json`;
        // a missing/unreadable meta sorts as "oldest" (empty string). Numeric
        // sid desc breaks ties (equal or both-missing last_active) so the
        // order stays fully deterministic.
        visible.sort_by(|a, b| {
            let la = self.session_last_active(a);
            let lb = self.session_last_active(b);
            lb.cmp(&la)
                .then_with(|| session_index(&b.id).cmp(&session_index(&a.id)))
        });
        // Released sessions of the same scope, ACL-filtered on the persisted
        // owner (the stopped-session gate `chat_can_access_sid` walks), sharing
        // this render's project-principal memo so one `state.json` read covers
        // every row of a slug.
        let released: Vec<(String, SessionMeta)> = self
            .released_session_metas(None)
            .into_iter()
            .filter(|(slug, meta)| {
                self.project_owner_visible_with(chat, slug, &meta.owner, &mut memo)
            })
            .collect();
        let released_here: Vec<&(String, SessionMeta)> = if all || is_web {
            released.iter().collect()
        } else {
            elsewhere += released.iter().filter(|(slug, _)| slug != &cur).count();
            released.iter().filter(|(slug, _)| slug == &cur).collect()
        };
        let detached_here = self
            .detached
            .values()
            .filter(|d| (all || d.slug == cur) && self.chat_can_access_sid(chat, &d.sid))
            .count();
        if is_web && visible.is_empty() && released_here.is_empty() {
            return "no sessions".to_string();
        }
        if visible.is_empty() && released_here.is_empty() && detached_here == 0 {
            if elsewhere > 0 {
                return format!(
                    "📁 当前项目: {cur}\n本项目暂无会话 —— ↓ 其他项目还有 {elsewhere} 个 → /sessions all"
                );
            }
            return format!("📁 当前项目: {cur}\n暂无会话 —— /new 开一个");
        }
        // One merged, bounded, recency-ordered candidate set. Residents keep
        // their HITL pin (they are the only rows that can be waiting), then
        // released rows follow — a session patele is holding open is the one
        // the reader is most likely to act on.
        let mut candidates: Vec<SessionRowSource<'_>> = visible
            .iter()
            .map(|s| SessionRowSource::Resident(s))
            .chain(
                released_here
                    .iter()
                    .map(|(slug, meta)| SessionRowSource::Released(slug, meta)),
            )
            .collect();
        let total = candidates.len();
        candidates.truncate(IM_SESSIONS_MAX_ROWS);
        // ── the web bare-row feed ─────────────────────────────────────────
        // `parse_sessions_reply` rejects the WHOLE reply if any line is not
        // `sid:project:vendor:role[ — suffix]`, so this variant keeps exactly
        // that shape: no banner, no tree indent, no ⏳/💤 prefix, no footer.
        // A released session is listed here too — it is a real, resumable
        // session, and after a restart NOTHING is resident, so a resident-only
        // feed would tell the web picker the fleet had vanished. Its
        // released-ness rides in the trailing suffix field, where the
        // statusline already lives.
        if is_web {
            let mut web_rows: Vec<String> = Vec::with_capacity(candidates.len());
            for source in &candidates {
                let base = format!(
                    "{}:{}:{}:{}",
                    source.sid(),
                    source.slug_of(&self.default_project),
                    source.vendor(),
                    source.role()
                );
                let mut tail: Vec<String> = Vec::new();
                if let Some(sfx) = self
                    .row_thread_status(source)
                    .await
                    .and_then(|st| st.status_suffix())
                {
                    tail.push(sfx);
                }
                if source.is_released() {
                    tail.push("💤 released".to_string());
                }
                web_rows.push(if tail.is_empty() {
                    base
                } else {
                    format!("{base} — {}", tail.join(" · "))
                });
            }
            return web_rows.join("\n");
        }
        // Render each candidate's row once, keyed by sid for the tree below.
        let mut rendered: std::collections::HashMap<String, String> =
            std::collections::HashMap::with_capacity(candidates.len());
        for source in &candidates {
            // P3 — model + ctx from the owning adapter's `thread_status` for a
            // resident session; from the session's persisted `status.json` for
            // a released one (the same file the adapter falls back to), so a
            // released row is as informative as patele can honestly make it.
            // Statusless adapters (bg / default) report `ThreadStatus::default()`
            // (no model / no context). Per-session failures degrade to the bare
            // row (never break the listing).
            let status = self.row_thread_status(source).await;
            // IM row: COMPACT, single-line, `.`-joined with no padding. Leads
            // with `sid vendor` (the SAME opening as the switch button —
            // `session_switch_options`: `sid vendor (title)`), then — when the
            // adapter reports them — `.model`, `.effort`, and `.window(pct%)`
            // context: the TOTAL window (absolute, via the same
            // `format_tokens` humanizer `ContextUsage::render` uses) + the
            // used percentage, but NOT the absolute used count. NO project
            // slug (the `📁 当前项目:` header already names it; `/sessions all`
            // spans projects without a per-row slug), NO role, NO `ctx` label
            // (all on /status); the title lives on the button; the vendor tag
            // + activity dot are gone.
            let vendor = source.vendor();
            let sid = source.sid().to_string();
            let mut row = format!("{sid} {vendor}");
            if let Some(st) = &status {
                if let Some(m) = st.model.as_deref().filter(|m| !m.is_empty()) {
                    row.push_str(&format!(".{}", strip_vendor_prefix(vendor, m)));
                }
                if let Some(e) = st.effort.as_deref().filter(|e| !e.is_empty()) {
                    row.push_str(&format!(".{e}"));
                }
                if let Some(ctx) = st.context.as_ref().filter(|c| c.window_tokens > 0) {
                    // Window known but occupancy not (a just-resumed ACP
                    // session, a vendor with no usage channel) renders `—`,
                    // never `0%` — the row must not claim an empty context.
                    let pct = match ctx.pct() {
                        Some(p) => format!("{p:.0}%"),
                        None => "—".to_string(),
                    };
                    row.push_str(&format!(".{}({pct})", format_tokens(ctx.window_tokens)));
                }
            }
            // v0.9.0 W2 (F2) — annotate the IM row with a non-local host.
            let host = source.host();
            if !host.is_empty() && host != "local" {
                row.push_str(&format!(" @{host}"));
            }
            // 💤 = released: real, resumable, just not holding a process.
            if source.is_released() {
                row.push_str(" 💤");
            }
            rendered.insert(sid, row);
        }
        // v0.9.0 W2 (F2) — IM tree: roots (a session with no VISIBLE parent —
        // a true root, or a parent in another project) sorted by sid, each
        // followed by its children indented `└─ ` (recursively). A parent-chain
        // cycle can never orphan a session: any unvisited row is appended flat.
        let visible_sids: std::collections::HashSet<&str> =
            candidates.iter().map(|s| s.sid()).collect();
        let mut children_of: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for source in &candidates {
            if let Some(p) = source.parent_sid() {
                if visible_sids.contains(p) {
                    children_of.entry(p).or_default().push(source.sid());
                }
            }
        }
        // Roots + children keep the ALREADY-computed candidate order (recency +
        // waiting-approval pin); the tree only adds indentation, never reorders
        // (so the ⏳ pin + recency sort above are preserved).
        let roots: Vec<&str> = candidates
            .iter()
            .filter(|source| {
                source
                    .parent_sid()
                    .map(|p| !visible_sids.contains(p))
                    .unwrap_or(true)
            })
            .map(|source| source.sid())
            .collect();
        let mut tree_rows: Vec<String> = Vec::with_capacity(candidates.len());
        let mut visited: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut stack: Vec<(&str, usize)> = roots.iter().rev().map(|r| (*r, 0usize)).collect();
        while let Some((sid, depth)) = stack.pop() {
            if !visited.insert(sid) {
                continue;
            }
            if let Some(row) = rendered.get(sid) {
                let prefix = if depth == 0 {
                    String::new()
                } else {
                    format!("{}└─ ", "   ".repeat(depth - 1))
                };
                tree_rows.push(format!("{prefix}{row}"));
            }
            if let Some(kids) = children_of.get(sid) {
                for k in kids.iter().rev() {
                    stack.push((k, depth + 1));
                }
            }
        }
        // Cycle-orphaned leftovers → flat, sorted by sid (never drop a row).
        let mut leftovers: Vec<&str> = candidates
            .iter()
            .map(|source| source.sid())
            .filter(|sid| !visited.contains(sid))
            .collect();
        leftovers.sort_by_key(|sid| session_index(sid));
        for sid in leftovers {
            if let Some(row) = rendered.get(sid) {
                tree_rows.push(row.clone());
            }
        }
        let mut out = format!("📁 当前项目: {cur}\n{}", tree_rows.join("\n"));
        // One sid, one body: sessions whose body from before a restart is still
        // finishing its turn are real and this chat's — list them, say what
        // they are, and name the two things that can be done about them.
        let detached_rows: Vec<String> = self
            .detached
            .values()
            .filter(|d| (all || d.slug == cur) && self.chat_can_access_sid(chat, &d.sid))
            .map(|d| {
                format!(
                    "⏳ {} detached — finishing a turn from before the patele restart (pid {}); \
                     messages queue behind it, /stop {} ends it now",
                    d.sid, d.body.pid, d.sid
                )
            })
            .collect();
        if !detached_rows.is_empty() {
            out.push('\n');
            out.push_str(&detached_rows.join("\n"));
        }
        if total > candidates.len() {
            out.push_str(&format!(
                "\n… 另有 {} 个会话(共 {total})—— /use <id> 直接进",
                total - candidates.len()
            ));
        }
        if elsewhere > 0 {
            out.push_str(&format!(
                "\n↓ 其他项目还有 {elsewhere} 个会话 → /sessions all"
            ));
        }
        out
    }

    /// Best-effort `last_active` (RFC3339) for a LIVE session from the catalog.
    /// Empty when metadata can't be resolved — sorts as "oldest" in
    /// [`render_sessions`]'s ordering without filesystem I/O.
    fn session_last_active(&self, s: &GatewaySession) -> String {
        self.session_catalog
            .get(&s.id)
            .map(|entry| entry.meta.last_active)
            .unwrap_or_default()
    }

    /// Best-effort user-facing title (v0.8.22 P1) for a LIVE session from the
    /// catalog. `None` when untitled or metadata can't be resolved.
    fn session_title(&self, s: &GatewaySession) -> Option<String> {
        self.session_catalog
            .get(&s.id)
            .and_then(|entry| entry.meta.title)
    }

    /// The daemon's own in-flight turn state for one session — [`LiveTurn`]
    /// when a turn is open right now, `None` when the session is between
    /// turns. Pure in-memory peeks (no I/O, no adapter round-trip), so callers
    /// can snapshot it under the gateway lock and do the file read after
    /// releasing it.
    ///
    /// The ONE place the `turn_started_at` / `last_event_at` pair is turned
    /// into a verdict: `/status`'s own header line and every activity surface
    /// (child rows, MCP, web) read it through here, so no surface can invent a
    /// second definition of "is this session mid-turn".
    fn live_turn(
        &self,
        session: &GatewaySession,
        now: Instant,
    ) -> Option<patele_core::stall::LiveTurn> {
        let started = session.turn_started_at.lock().ok().and_then(|g| *g)?;
        let last_event = session.last_event_at.lock().ok().and_then(|g| *g);
        // Silence is measured within THIS turn: `last_event_at` is written only
        // by the pump, so a freshly submitted turn still carries the PREVIOUS
        // turn's last event and would open minutes-silent. Clamp to the turn's
        // own start.
        let baseline = last_event.map_or(started, |ev| ev.max(started));
        let mut stuck_after = gateway_turn_timeout_duration();
        if stuck_after.is_zero() {
            // Watchdog disabled → keep a fixed threshold so STUCK still works.
            stuck_after = std::time::Duration::from_secs(300);
        }
        Some(patele_core::stall::LiveTurn {
            silent_seconds: now.saturating_duration_since(baseline).as_secs(),
            elapsed_seconds: now.saturating_duration_since(started).as_secs(),
            stuck_after_seconds: stuck_after.as_secs(),
            started_at: started,
        })
    }

    /// In-flight turns for every tracked session, keyed by sid. The out-of-crate
    /// half of `Gateway::live_turn`: web / MCP grab this under the same lock
    /// that hands them `session_views()`, then classify after dropping it.
    pub fn live_turns(&self) -> std::collections::HashMap<String, patele_core::stall::LiveTurn> {
        let now = Instant::now();
        self.sessions
            .values()
            .filter_map(|s| self.live_turn(s, now).map(|live| (s.id.clone(), live)))
            .collect()
    }

    /// One session's in-flight turn by sid — [`Gateway::live_turns`] for callers
    /// that classify a single session (MCP `agent_read`).
    pub fn live_turn_for(&self, sid: &str) -> Option<patele_core::stall::LiveTurn> {
        self.sessions
            .get(sid)
            .and_then(|s| self.live_turn(s, Instant::now()))
    }

    /// Classify live sessions through the shared resolver
    /// (`patele_core::stall::classify_session_activity`) — projected progress
    /// truth folded with the daemon's in-flight turns, the same
    /// `working|idle|stale|stuck` vocabulary MCP `agent_read` and the web
    /// session list report. Each distinct project is snapshotted once from the
    /// incremental projection; an up-to-date byte cursor makes this a stat plus
    /// an in-memory clone rather than a journal scan.
    fn session_activity_snapshot(
        &self,
        sessions: &[&GatewaySession],
    ) -> std::collections::HashMap<String, String> {
        let mut projections = std::collections::HashMap::new();
        for session in sessions {
            projections
                .entry(session.project.clone())
                .or_insert_with(|| {
                    self.progress_projection
                        .as_ref()
                        .map(|projection| projection.project_snapshot(&session.project))
                        .unwrap_or_default()
                });
        }
        let now = chrono::Utc::now();
        let mono = Instant::now();
        sessions
            .iter()
            .map(|session| {
                let projection = projections
                    .get(&session.project)
                    .expect("every requested project was classified");
                let silent = projection
                    .last_valid
                    .as_ref()
                    .and_then(|event| patele_core::stall::progress_event_age_seconds(event, now))
                    .unwrap_or(0);
                let activity = projection.session_activity(
                    &session.id,
                    silent,
                    self.live_turn(session, mono),
                    now,
                );
                (session.id.clone(), activity.status.activity.to_string())
            })
            .collect()
    }

    /// v0.8.19 — PULL-only deep view for `/status`: the chat's CURRENT
    /// (focused) session in depth (`/sessions` is the fleet list). Same ACL as
    /// [`render_sessions`]; pure rendering (no side effects, no push, no
    /// mutation) — it only renders when the user types `/status`.
    ///
    /// ONE card for every residency: the focus resolves to a
    /// [`SessionRowSource`] (resident = the live-map entry, released = the
    /// persisted `meta.json`), [`Gateway::status_card`] gathers the facts once
    /// and [`StatusCard::render`] lays them out once. A focus pointing at a
    /// RELEASED session is not a missing focus: the session is real, the next
    /// message resumes it, and the reader wants to know which one they are
    /// pointed at — so it gets the same card with `💤 released` as its run
    /// state. (2026-08-30 IM report: a second, hand-copied renderer for the
    /// released case stopped after the resume line, silently dropping the
    /// account-usage row and the `/sessions` + `/projects` footer. There is
    /// no second renderer any more.)
    /// The `/status` card.
    async fn render_status(&self, chat: &ChatKey) -> String {
        let mut memo = ProjectPrincipalMemo::new();
        let visible: Vec<&GatewaySession> = self
            .sessions
            .values()
            .filter(|s| self.chat_can_access_with(chat, s, &mut memo))
            .collect();
        // Resolve the focused sid; if none is set (or it has gone), point at
        // /use rather than guess which session is "current".
        let cur_sid = self.current_session.get(chat);
        let focused_resident = cur_sid
            .as_ref()
            .and_then(|sid| visible.iter().copied().find(|s| &s.id == sid));
        let focused_released = match (&focused_resident, cur_sid.as_deref()) {
            (None, Some(sid)) => self.released_focus(chat, sid, &mut memo),
            _ => None,
        };
        let focus = match (focused_resident, &focused_released) {
            (Some(s), _) => SessionRowSource::Resident(s),
            (None, Some((slug, meta))) => SessionRowSource::Released(slug, meta),
            (None, None) => {
                // No focused session — keep the user oriented by leading with the
                // current project, then point at the right next step: a fresh project
                // wants a first message; a project with sessions wants `/use`.
                // Released sessions count: they are exactly what `/use` can reach.
                let released_visible: Vec<(String, SessionMeta)> = self
                    .released_session_metas(None)
                    .into_iter()
                    .filter(|(slug, meta)| {
                        self.project_owner_visible_with(chat, slug, &meta.owner, &mut memo)
                    })
                    .collect();
                if visible.is_empty() && released_visible.is_empty() {
                    return "no sessions — start one with /new".to_string();
                }
                let cur = self.current_project_label(chat);
                let in_proj = visible.iter().filter(|s| s.project == cur).count()
                    + released_visible
                        .iter()
                        .filter(|(slug, _)| slug == &cur)
                        .count();
                return if in_proj > 0 {
                    format!(
                        "📁 当前项目: {cur}\n无当前会话 —— /use <id> 选一个驱动(本项目 {in_proj} 个;/sessions 看全部)"
                    )
                } else {
                    format!("📁 当前项目: {cur}\n本项目暂无会话 —— 发条消息开一个(或 /new)")
                };
            }
        };
        self.status_card(chat, &focus, &visible).await.render()
    }

    /// The `/status` focus when the chat's current sid is one patele holds no
    /// process for: the session's persisted facts, provided it is real,
    /// released (resumable — not stopped / external / detached) and visible to
    /// `chat`. `None` lets the caller fall through to its "no current session"
    /// wording. Pure lookup — the card itself is gathered by
    /// [`Gateway::status_card`] exactly as for a resident session.
    fn released_focus(
        &self,
        chat: &ChatKey,
        sid: &str,
        memo: &mut ProjectPrincipalMemo,
    ) -> Option<(String, SessionMeta)> {
        if self.sessions.contains_key(sid) || self.detached.contains_key(sid) {
            return None;
        }
        let (slug, _, meta) = self.find_meta_for_sid(sid).ok()?;
        (meta.is_resumable() && self.project_owner_visible_with(chat, &slug, &meta.owner, memo))
            .then_some((slug, meta))
    }

    /// The `📍` run state of a RESIDENT session. Same in-flight verdict the
    /// child rows / MCP / web get ([`Gateway::live_turn`]) — this only dresses
    /// it with durations: a turn in flight ⇒ 🔵 working; silent past the idle
    /// window ⇒ 🔴 stuck — EXCEPT a BLOCKING subagent is an AUTHORITATIVE
    /// "still working" signal (straight from pi) that overrides the
    /// silence heuristic, so a main session quietly awaiting one never
    /// mis-reads idle/stuck. Turn-OUTLIVING tasks (background workflows /
    /// shells / monitors, and async `Agent` launches the vendor reports as
    /// background) do NOT override: they survive the spawning turn by design,
    /// so a leftover run must not mask a genuinely stuck later turn. Same
    /// vocabulary as the harness turn-end eviction
    /// (`RunningTask::outlives_turn`).
    fn status_run_state(&self, s: &GatewaySession, running: &[RunningTask]) -> StatusRunState {
        let turn_scoped_running = running.iter().any(|t| !t.outlives_turn());
        match self.live_turn(s, Instant::now()) {
            None => StatusRunState::Idle,
            Some(l) if l.is_stuck() && !turn_scoped_running => StatusRunState::Stuck {
                silent: std::time::Duration::from_secs(l.silent_seconds),
            },
            Some(l) => StatusRunState::Working {
                elapsed: std::time::Duration::from_secs(l.elapsed_seconds),
            },
        }
    }

    /// Gather every fact on the `/status` card for `focus` — the ONE place the
    /// card is assembled, for a resident and a released session alike.
    /// Residency decides only WHERE the session's own facts are read from —
    /// the live adapter, or the persisted `meta.json` + `status.json` through
    /// the same [`Gateway::row_thread_status`] the `/sessions` rows use — and
    /// leaves the one fact a released session cannot have (its running tasks)
    /// empty; nothing is invented. Everything chat-scoped — the delegated
    /// children, the `/sessions` + `/projects` footer — is gathered the same
    /// way regardless of residency.
    async fn status_card(
        &self,
        chat: &ChatKey,
        focus: &SessionRowSource<'_>,
        visible: &[&GatewaySession],
    ) -> StatusCard {
        let slug = focus.slug_of(&self.default_project).to_string();
        let sid = focus.sid().to_string();
        let vendor = focus.vendor_kind();

        // Pull the harness-reported facts FROM the harness — never folded by
        // patele: the model/effort/ctx/goal status (live, or its persisted
        // snapshot) and the running subagent/workflow list (pi's own
        // `system:task_*` lifecycle — only a resident session has one).
        let status = self.row_thread_status(focus).await;
        let (run_state, running, narration) = match focus {
            SessionRowSource::Resident(s) => {
                let running = s.adapter.running_tasks(&s.thread).await;
                // What the running turn has said so far — the adapter holds a
                // bounded tail already (no scan, no IO), which is exactly why
                // `/status` can afford to show it (GitHub #206 P1).
                let narration = s.adapter.in_flight_narration(&s.thread);
                (self.status_run_state(s, &running), running, narration)
            }
            SessionRowSource::Released(..) => (StatusRunState::Released, Vec::new(), None),
        };
        // The ledger half — title / turn / cost / tokens and the spawn-time
        // model + effort picks — lives in `meta.json` for both residencies:
        // the catalog entry for a resident session, the focus's own meta for a
        // released one. Fallback chains are the same for both.
        let meta = match focus {
            SessionRowSource::Resident(s) => self.session_catalog.get(&s.id).map(|e| e.meta),
            SessionRowSource::Released(_, meta) => Some((*meta).clone()),
        };
        let metrics = patele_harness::TurnStatus {
            model: status.as_ref().and_then(|st| st.model.clone()).or_else(|| {
                meta.as_ref()
                    .and_then(|m| m.observed_model.clone().or_else(|| m.model.clone()))
            }),
            context: status.as_ref().and_then(|st| st.context),
            turn: meta.as_ref().map(|m| m.turn_count).unwrap_or(0),
            cost_usd: meta.as_ref().and_then(|m| m.cost_usd),
            tokens_total: meta.as_ref().and_then(|m| m.tokens_total),
        };
        let effort = status
            .as_ref()
            .and_then(|st| st.effort.clone())
            .or_else(|| meta.as_ref().and_then(|m| m.effort.clone()))
            .filter(|e| !e.is_empty());
        let goal = status.as_ref().and_then(|st| st.goal.clone());
        let stop_hook_blocks = status.as_ref().and_then(|st| st.stop_hook_blocks);

        // Direct delegated children belong on the root's deep status card:
        // their work explains why an otherwise-idle parent is still waiting.
        // Only live, chat-visible children participate. Deeper descendants
        // are intentionally collapsed to a count to keep the phone card small.
        let mut direct_children: Vec<&GatewaySession> = visible
            .iter()
            .copied()
            .filter(|child| child.parent_sid.as_deref() == Some(sid.as_str()))
            .collect();
        direct_children.sort_by_key(|child| session_index(&child.id));
        let child_activity = self.session_activity_snapshot(&direct_children);
        let children: Vec<StatusChild> = direct_children
            .iter()
            .map(|child| StatusChild {
                sid: child.id.clone(),
                vendor: child.vendor,
                activity: child_activity
                    .get(&child.id)
                    .cloned()
                    .unwrap_or_else(|| "idle".to_string()),
                title: self
                    .session_title(child)
                    .and_then(|title| truncate_title(&title))
                    .unwrap_or_else(|| "—".to_string()),
            })
            .collect();
        let mut descendants: HashSet<String> = direct_children
            .iter()
            .map(|child| child.id.clone())
            .collect();
        let mut frontier: Vec<String> = descendants.iter().cloned().collect();
        while let Some(parent) = frontier.pop() {
            for descendant in visible {
                if descendant.id != sid
                    && descendant.parent_sid.as_deref() == Some(parent.as_str())
                    && descendants.insert(descendant.id.clone())
                {
                    frontier.push(descendant.id.clone());
                }
            }
        }
        let deeper_descendants = descendants.len().saturating_sub(direct_children.len());

        // Footer: the rest of the fleet lives in /sessions. Split by project so
        // the counts line up with the project-scoped `/sessions` (same project)
        // vs the full-fleet `/sessions all` (other projects). The last line
        // points at the full project list with a live count; count only the
        // projects THIS chat may see (same ACL as `/projects`), so the pointer
        // never advertises another owner's projects.
        let same_project_others = visible
            .iter()
            .filter(|o| o.project == slug && o.id != sid)
            .count();
        let visible_projects = self.visible_project_slugs(chat).len();

        StatusCard {
            title: meta.and_then(|m| m.title),
            // Project working-tree PATH — resolved from the loaded project map
            // (slug → dir) for both residencies; omitted if the project isn't
            // mapped.
            dir: self.projects.get(&slug).cloned(),
            resume: focus.vendor_uuid(),
            role: focus.role().to_string(),
            slug,
            sid,
            run_state,
            metrics,
            vendor,
            effort,
            running,
            narration,
            goal,
            stop_hook_blocks,
            children,
            deeper_descendants,
            same_project_others,
            visible_projects,
        }
    }

    fn render_projects(&self, chat: &ChatKey) -> String {
        // `visible_project_slugs` reads the SAME source web / `patele status` use
        // — `collect_projects` (config.yaml filtered to projects that have an
        // on-disk `state.json`) — filtered by the SAME per-owner ACL web applies,
        // so IM `/projects` never diverges from the other surfaces: a
        // half-registered project (in config, no state.json) shows in NEITHER, a
        // removed project disappears from BOTH, and each owner sees only its own.
        self.visible_project_slugs(chat).join("\n")
    }

    /// Reconcile live `patele-chat-*` process names against tracked sessions.
    ///
    /// A live name equal to some tracked session's canonical name
    /// ([`chat_session_name`]) is `tracked`; the rest are `orphans` — processes
    /// that outlived a prior daemon and were never recorded by this one.
    /// Matching is by *computed* canonical name (not by parsing the live name),
    /// so dash-containing slugs are unambiguous; parsing is only used to
    /// describe orphans for display.
    ///
    /// v0.8.8 F1 — the canonical name keys on the `sid` (`patele-chat-<slug>-
    /// <sid>`), so the tracked set MUST be computed from `(project, id)` to
    /// match the pane name the adapter actually spawns; using role here would
    /// misjudge every live pane as an orphan.
    pub fn reconcile_chat_sessions(&self, live_chat_names: &[String]) -> SessionInventory {
        let tracked_names: std::collections::BTreeSet<String> = self
            .sessions
            .values()
            .map(|s| chat_session_name(&s.project, &s.id))
            .collect();
        // Bare-path call binds to the free function below, not this method.
        reconcile_chat_sessions(&tracked_names, live_chat_names)
    }

    /// Enumerate live chat sessions from `backend` and reconcile them against
    /// tracked sessions. Production entry for daemon startup / a global session
    /// view. Read-only — never kills (the "never auto-kill a long session"
    /// redline; reclaim stays an explicit, opt-in action).
    pub async fn inventory_via_backend(
        &self,
        backend: &dyn ProcessBackend,
    ) -> Result<SessionInventory> {
        let live = patele_harness::list_chat_sessions(backend).await?;
        Ok(self.reconcile_chat_sessions(&live))
    }

    /// Render a global session inventory for an operator: every tracked session
    /// (`id:project:vendor:role`) plus any orphaned `patele-chat-*` processes,
    /// each flagged for explicit reclaim. Global (not per-chat): orphan names
    /// don't carry an owning chat, so this is intentionally not part of the
    /// per-chat `/sessions` view.
    pub fn render_all_sessions(&self, live_chat_names: &[String]) -> String {
        let inventory = self.reconcile_chat_sessions(live_chat_names);
        let mut lines: Vec<String> = self
            .sessions
            .values()
            .map(|s| format!("{}:{}:{}:{}", s.id, s.project, vendor_str(s.vendor), s.role))
            .collect();
        lines.sort();
        for orphan in &inventory.orphans {
            lines.push(format!(
                "orphan {} (slug={} sid={}) — untracked, reclaim explicitly",
                orphan.name, orphan.slug, orphan.sid
            ));
        }
        if lines.is_empty() {
            "no sessions".to_string()
        } else {
            lines.join("\n")
        }
    }

    // =================================================================
    // V0.8.6 W5b — resource-API spine. Public, web-facing accessors that
    // compose the existing private internals so `patele-web` can drive
    // sessions over HTTP without reaching into the gateway's private maps.
    // =================================================================

    /// Snapshot every tracked session as a [`SessionView`] (W5b). Holds the
    /// gateway only long enough to clone scalar fields and catalog metadata;
    /// no filesystem access or `.await` occurs under the lock. A session is
    /// `current` when it is the active session for at least one routed chat.
    /// v0.8.22 P0-3 — ordered by `last_active` desc (numeric sid desc
    /// tiebreak for equal/missing `last_active`), replacing the old
    /// creation-order (`session_index` ascending) sort so the REST session
    /// list reads recency-first like the IM `/sessions` view.
    pub fn session_views(&self) -> Vec<SessionView> {
        let current: std::collections::HashSet<String> =
            self.current_session.values().into_iter().collect();
        let mut views: Vec<SessionView> = self
            .sessions
            .values()
            .map(|s| {
                // Every live write path synchronously refreshes the catalog.
                // A missing entry degrades to empty display fields without
                // turning this locked snapshot back into a disk-read loop.
                let meta = self.session_catalog.get(&s.id).map(|entry| entry.meta);
                let created_at = meta
                    .as_ref()
                    .map(|m| m.created_at.clone())
                    .unwrap_or_default();
                let last_active = meta
                    .as_ref()
                    .map(|m| m.last_active.clone())
                    .unwrap_or_default();
                let title = meta.as_ref().and_then(|m| m.title.clone());
                let turn_count = meta.as_ref().map(|m| m.turn_count).unwrap_or(0);
                let cost_usd = meta.as_ref().and_then(|m| m.cost_usd);
                let tokens_total = meta.as_ref().and_then(|m| m.tokens_total);
                // The requested pick wins when present; the vendor-reported
                // model fills the gap (an A2A child spawned on the vendor
                // default would otherwise never show one).
                let model = meta
                    .as_ref()
                    .and_then(|m| m.model.clone().or_else(|| m.observed_model.clone()));
                SessionView {
                    sid: s.id.clone(),
                    project: s.project.clone(),
                    role: s.role.clone(),
                    vendor: vendor_str(s.vendor).to_string(),
                    permission_mode: s.permission_mode.as_str().to_string(),
                    protocol: s.protocol.as_str().to_string(),
                    host: if s.host.is_empty() {
                        "local".to_string()
                    } else {
                        s.host.clone()
                    },
                    current: current.contains(&s.id),
                    status: "live".to_string(),
                    residency: RESIDENCY_RESIDENT.to_string(),
                    last_activity_seconds: None,
                    created_at,
                    last_active,
                    title,
                    turn_count,
                    cost_usd,
                    tokens_total,
                    model,
                    parent_sid: s.parent_sid.clone(),
                    delegation_depth: s.delegation_depth,
                    // Every row of the live map is by definition a session
                    // patele holds a thread for.
                    driveable: true,
                    detached: None,
                    // Filled in by whoever pays the per-row transcript tail read.
                    context_pct: None,
                }
            })
            .collect();
        // THE merge point for external ledger nodes: every consumer of
        // `session_views()` (web agents graph, `/status`, projects, the REST
        // session list, MCP `agent_read` + its parent validation) sees a
        // hand-started client because it is merged HERE and nowhere else — so a
        // new consumer inherits it instead of having to remember a second map.
        views.extend(self.external_nodes.values().map(external_node_view));
        // Detached bodies (2026-08-19): the session is real and alive — just
        // not driven from here until its body exits. Merged HERE for the same
        // reason external nodes are: every consumer inherits the row.
        views.extend(self.detached.values().map(|d| {
            let meta = self.session_catalog.get(&d.sid).map(|entry| entry.meta);
            detached_body_view(d, meta.as_ref(), &current)
        }));
        views.sort_by(|a, b| {
            b.last_active
                .cmp(&a.last_active)
                .then_with(|| session_index(&b.sid).cmp(&session_index(&a.sid)))
        });
        views
    }

    /// **The one residency resolver.** Where a sid sits on the residency axis
    /// right now: `resident` | `detached` | `external` | `stopped` |
    /// `released`, or `None` for a sid patele has never heard of.
    ///
    /// Every surface that wants to say "is patele holding this session"
    /// answers here, the same way every surface that wants to say "what is it
    /// doing" answers through `patele_core::stall::classify_session_activity`.
    /// Two axes, two resolvers, no third opinion.
    pub fn session_residency(&self, sid: &str) -> Option<&'static str> {
        if self.sessions.contains_key(sid) {
            return Some(RESIDENCY_RESIDENT);
        }
        if self.detached.contains_key(sid) {
            return Some(RESIDENCY_DETACHED);
        }
        let (_slug, _dir, meta) = self.find_meta_for_sid(sid).ok()?;
        Some(residency_of_meta(&meta))
    }

    /// Durable facts for one sid, using the same catalog as session listings.
    /// Read-only detail surfaces need neither a fleet listing nor a disk scan.
    pub fn session_meta_snapshot(&self, sid: &str) -> Option<SessionMeta> {
        self.find_meta_for_sid(sid).ok().map(|(_, _, meta)| meta)
    }

    /// Every RELEASED session of the given projects — real, resumable, and
    /// simply not holding a process right now. `slugs = None` means every
    /// project the gateway has loaded.
    ///
    /// Rows are built from persisted facts only (`meta.json`), because that IS
    /// all there is: `status`/`last_activity_seconds` are left for the caller's
    /// activity resolver to fill from the progress projection, exactly as they
    /// are for a resident row. `driveable` is `true` — sending one work
    /// resumes it (`cold_resume_absent_sid`), which is the whole point of
    /// releasing rather than stopping.
    ///
    /// Reads each project's `.patele/chat/*/meta.json` set from disk, so this
    /// is for user-/agent-triggered listings, not for a poll loop.
    pub fn released_session_views(
        &self,
        slugs: Option<&std::collections::HashSet<String>>,
    ) -> Vec<SessionView> {
        let current: std::collections::HashSet<String> =
            self.current_session.values().into_iter().collect();
        self.released_session_metas(slugs)
            .iter()
            .map(|(slug, meta)| released_session_view(meta, slug, &current))
            .collect()
    }

    /// The `(slug, meta)` pairs behind [`Self::released_session_views`], for
    /// callers that also need a fact the view does not carry (the IM listing
    /// ACL-filters on `meta.owner`). Recency-ordered, catalog-warming.
    pub(crate) fn released_session_metas(
        &self,
        slugs: Option<&std::collections::HashSet<String>>,
    ) -> Vec<(String, SessionMeta)> {
        let mut out: Vec<(String, SessionMeta)> = Vec::new();
        for (slug, dir) in &self.projects {
            if slugs.is_some_and(|wanted| !wanted.contains(slug)) {
                continue;
            }
            for meta in list_session_metas(dir) {
                if !meta.is_resumable()
                    || self.sessions.contains_key(&meta.sid)
                    || self.detached.contains_key(&meta.sid)
                {
                    continue;
                }
                self.session_catalog.insert(dir, &meta);
                out.push((slug.clone(), meta));
            }
        }
        out.sort_by(|(_, a), (_, b)| {
            b.last_active
                .cmp(&a.last_active)
                .then_with(|| session_index(&b.sid).cmp(&session_index(&a.sid)))
        });
        out
    }

    /// Number of lazy catalog disk reads since gateway construction.
    pub fn session_catalog_disk_reads(&self) -> u64 {
        self.session_catalog.disk_reads()
    }

    /// Persist session metadata and synchronously refresh the in-memory index.
    /// Every gateway-owned metadata write routes through this choke point.
    pub(crate) fn persist_session_meta(
        &self,
        project_dir: &Path,
        meta: &SessionMeta,
    ) -> Result<()> {
        self.session_catalog.write(project_dir, meta)
    }

    /// `docs-local/issues/#203` — a re-spawn may come back on a DIFFERENT
    /// vendor thread than `meta.vendor_uuid` names: the adapter's resume-first
    /// ladder fell back to a fresh thread (legacy harness: the old one was archived or
    /// its rollout is gone). `meta.json` is the resume key the next rebuild
    /// reads, so the new id has to land there — otherwise every later cold
    /// resume retries the dead thread, falls back again, and loses the
    /// context a second time. Both re-spawn applies (dead-child resume and
    /// rebuild-from-meta) call this, so no path can drift. Best-effort: a
    /// meta write failure never fails the resume that already succeeded.
    fn rekey_vendor_uuid(&self, sid: &str, project_dir: &Path, thread: &ThreadHandle) {
        let Some(uuid) = thread_vendor_uuid(thread) else {
            return;
        };
        let Some(mut meta) = self
            .session_catalog
            .find_or_load(sid, &self.projects)
            .map(|entry| entry.meta)
        else {
            return;
        };
        if meta.vendor_uuid == uuid {
            return;
        }
        tracing::info!(
            %sid,
            from = %meta.vendor_uuid,
            to = %uuid,
            "patele-im: re-spawn came back on a new vendor thread; re-keying meta.vendor_uuid"
        );
        meta.vendor_uuid = uuid;
        if let Err(error) = self.persist_session_meta(project_dir, &meta) {
            tracing::warn!(%sid, %error, "patele-im: failed to persist re-keyed vendor_uuid");
        }
    }

    // ── external ledger nodes (hand-started clients) ──────────────────────────

    /// Mint the ledger node for a hand-started client that just enrolled over
    /// `POST /mcp`: a real sid, a real `meta.json`, a real place in the
    /// delegation tree — and deliberately no row in the live map. Returns the
    /// sid, which the caller binds to the client's `Mcp-Session-Id`
    /// ([`crate::native_bindings::NativeBindings::attach_session`]).
    ///
    /// This is what stops a hand-started agent's `agent` children from
    /// mounting as ROOTS: they now have a parent that exists in the ledger.
    /// `owner` is the enrollment credential's identity (never self-reported) and
    /// `slug` must already be a registered project — execution location is a
    /// project property, so an unknown slug is an error, not a default.
    pub fn register_external_node(
        &mut self,
        slug: &str,
        owner: &str,
        client: &str,
    ) -> Result<String> {
        self.ensure_project_loaded(slug);
        // Resolve the project BEFORE the counter bump so a rejected enrollment
        // doesn't burn an `s{n}`.
        let cwd = self
            .projects
            .get(slug)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project: {slug}"))?;
        self.next_session += 1;
        // Make the counter durable BEFORE the sid is used (a later failure then
        // leaves a harmless gap, never a reused sid — red line: monotonic).
        self.persist_next_sid()?;
        let sid = format!("s{}", self.next_session);
        let meta = crate::external_nodes::external_node_meta(
            &sid,
            slug,
            owner,
            client,
            crate::external_nodes::vendor_from_client(client),
        );
        // Same durable write the managed path uses: one `meta.json` shape means
        // a later takeover is a field flip, not a data migration.
        self.persist_session_meta(&cwd, &meta)?;
        self.external_nodes.insert(sid.clone(), meta);
        Ok(sid)
    }

    /// The ledger node for `sid`, or `None` when `sid` is not an enrolled
    /// hand-started client (unknown, or a managed session).
    pub fn external_node(&self, sid: &str) -> Option<SessionMeta> {
        self.external_nodes.get(sid).cloned()
    }

    /// Whether `sid` is an enrolled hand-started client — i.e. a visible
    /// session that patele must refuse to drive
    /// ([`crate::external_nodes::not_driveable_error`]).
    pub fn is_external_node(&self, sid: &str) -> bool {
        self.external_nodes.contains_key(sid)
    }

    /// Retire an external node: the client's MCP `DELETE`, or the idle sweep
    /// that reaps the far more common case of a client that just exited.
    /// Returns whether it was still indexed (so a second close is a no-op, not
    /// an error).
    ///
    /// The `meta.json` deliberately STAYS on disk — exactly like a stopped
    /// managed session's — so the delegation history of whatever it spawned
    /// keeps resolving to a real node.
    pub fn close_external_node(&mut self, sid: &str) -> bool {
        self.external_nodes.remove(sid).is_some()
    }

    // ── v0.8.21 history / resume / external-import ────────────────────────────

    /// List *stopped* patele sessions for a project — sessions with a
    /// `meta.json` on disk that are NOT currently in the live map.
    /// Returns them sorted by `last_active` descending (scan-on-demand,
    /// called lazily from the web UI "expand history" affordance).
    pub fn list_history_sessions(&mut self, slug: &str) -> Vec<SessionMeta> {
        // A workspace registered after daemon startup may not be in the
        // in-memory map yet; load it from the catalog before scanning its
        // session records.
        self.ensure_project_loaded(slug);
        let Some(cwd) = self.projects.get(slug).cloned() else {
            return vec![];
        };
        let live_sids: HashSet<String> = self.sessions.keys().cloned().collect();
        let mut metas = list_session_metas(&cwd);

        // Also list Pi's own native sessions for this workspace, exactly like
        // `pi /resume`. Sessions patele already knows (meta sidecars, or a
        // header id matching a meta) are skipped; the rest are adopted into
        // patele metadata so the normal resume path works on them too.
        let (known_files, known_ids) = known_pi_sessions(&cwd, &metas);
        let deleted = deleted_pi_sessions(&cwd);
        for pi in list_pi_sessions(&cwd) {
            let canonical = pi.path.canonicalize().unwrap_or_else(|_| pi.path.clone());
            if known_files.contains(&canonical)
                || known_ids.contains(&pi.id)
                || deleted.contains(&pi.id)
                || deleted.contains(&canonical.to_string_lossy().to_string())
            {
                continue;
            }
            match self.adopt_pi_session(slug, &cwd, &pi) {
                Ok(meta) => metas.push(meta),
                Err(err) => {
                    tracing::warn!(%slug, session = %pi.id, %err, "could not adopt Pi session file");
                }
            }
        }

        for meta in &metas {
            self.session_catalog.insert(&cwd, meta);
        }
        metas.retain(|m| !live_sids.contains(&m.sid));
        metas.sort_by(|a, b| {
            b.last_active
                .cmp(&a.last_active)
                .then_with(|| session_index(&b.sid).cmp(&session_index(&a.sid)))
        });
        metas
    }

    /// Adopt one pre-existing Pi native session into patele metadata + the Pi
    /// sidecar so the ordinary history/resume path can reopen it.
    fn adopt_pi_session(
        &mut self,
        slug: &str,
        cwd: &Path,
        pi: &PiSessionFile,
    ) -> Result<SessionMeta> {
        let chat_base = cwd.join(".patele").join("chat");
        let sid = loop {
            self.next_session += 1;
            let candidate = format!("s{}", self.next_session);
            if !chat_base.join(&candidate).exists() && !self.sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        self.persist_next_sid()?;
        let owner = patele_core::ProjectState::load(&PatelePaths::project_state_in(cwd))
            .ok()
            .and_then(|state| state.owner)
            .unwrap_or_else(|| "user:web-api".to_string());
        let observed_model = pi
            .observed_model
            .as_deref()
            .map(str::trim)
            .filter(|model| model.contains('/'))
            .map(str::to_string);
        let meta = SessionMeta {
            sid: sid.clone(),
            slug: slug.to_string(),
            vendor: AgentVendor::Pi,
            protocol: SessionProtocol::StreamJson,
            role: String::new(),
            permission_mode: PermissionMode::Skip,
            owner,
            vendor_uuid: pi.id.clone(),
            model: None,
            observed_model,
            effort: None,
            mode: None,
            model_pinned_generation: None,
            host: "local".to_string(),
            created_at: pi.created_at.clone(),
            last_active: pi.last_active.clone(),
            origin: SessionOrigin::Adopted,
            title: pi.title.clone(),
            title_source: pi.title.as_ref().map(|_| TitleSource::Vendor),
            turn_count: pi.turn_count,
            cost_usd: None,
            tokens_total: None,
            role_sha: None,
            skills_sha: None,
            trigger: Some("import".to_string()),
            parent_sid: None,
            spawned_by_role: None,
            delegation_depth: 0,
            tool_face: None,
            managed_by: Default::default(),
            stopped_at: None,
        };
        write_session_meta(cwd, &meta)?;
        let sidecar_path = chat_base.join(&sid).join("pi-state.json");
        let sidecar = serde_json::json!({
            "session_id": pi.id,
            "session_file": pi.path,
            "pi_version": "",
            "role_prompt_sha": null,
            "model": null,
            "effort": null,
            "role": "",
        });
        atomic_write_durable(
            &sidecar_path,
            serde_json::to_string_pretty(&sidecar)?.as_bytes(),
        )?;
        self.session_catalog.insert(cwd, &meta);
        Ok(meta)
    }

    /// Resume a *stopped* patele session by its sid: read `meta.json`, re-insert
    /// into the live map, spawn the child via the fidelity ladder, persist state.
    /// The `caller` chat becomes the `reply_to` target for this session.
    /// Returns the sid on success so the caller can navigate to it.
    pub async fn resume_stopped_session(
        &mut self,
        sid: &str,
        caller_identity: &str,
        expected_slug: Option<&str>,
    ) -> Result<String> {
        let caller = ChatKey::from_identity(caller_identity)
            .unwrap_or_else(|| ChatKey::new("web", "web-api", "web-api"));
        self.resume_stopped_session_as(sid, caller, expected_slug)
            .await
    }

    /// [`Self::resume_stopped_session`] for a caller already resolved to a
    /// concrete chat key — one that may carry a THREAD, which an identity
    /// string (`"channel:chat_id"`) cannot, so the resumed session's focus
    /// lands in the thread that asked for it rather than at conversation level.
    async fn resume_stopped_session_as(
        &mut self,
        sid: &str,
        caller: ChatKey,
        expected_slug: Option<&str>,
    ) -> Result<String> {
        // Guard: already live.
        if self.sessions.contains_key(sid) {
            return Ok(sid.to_string());
        }
        // Find which project this session belongs to.
        let (slug, cwd, meta) = self.find_meta_for_sid(sid)?;
        // ACL: the web caller is authorised for a SPECIFIC project (the URL
        // slug). `find_meta_for_sid` resolves the sid across ALL projects, so
        // without this guard a tenant authorised for project A could resume a
        // session belonging to project B by passing B's sid under A's slug.
        // Bind the resolved project to the caller's authorised slug. (The IM
        // path passes `None` — it owner-checks via `project_session_owner_visible`
        // before calling, which is the IM equivalent of this project gate.)
        if let Some(exp) = expected_slug {
            if exp != slug {
                anyhow::bail!("session {sid} does not belong to project {exp}");
            }
        }
        // Cold-start rebuild from meta.json — the SINGLE rebuild path (shared
        // with import + daemon-restart restore). Spawns via the resume ladder,
        // mints a fresh secret, inserts into the live map, starts the pump.
        self.rebuild_session_from_meta(&slug, cwd, &meta, caller.clone())
            .await?;
        self.focus_session(&caller, sid);
        self.persist_routing()?;
        Ok(sid.to_string())
    }

    /// Lock-narrowed stopped-session resume used by HTTP/MCP entry points.
    /// Planning and fenced apply are brief; the vendor handshake runs without
    /// the daemon-wide gateway mutex.
    pub async fn resume_stopped_session_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        caller_identity: &str,
        expected_slug: Option<&str>,
        deadline: GatewayDeadline,
    ) -> Result<String> {
        let caller = ChatKey::from_identity(caller_identity)
            .unwrap_or_else(|| ChatKey::new("web", "web-api", "web-api"));
        Self::resume_stopped_session_shared_as(gateway, sid, caller, expected_slug, deadline).await
    }

    /// [`Self::resume_stopped_session_shared`] for a caller already resolved
    /// to a concrete chat key — one that may carry the session's THREAD, which
    /// an identity string (`"channel:chat_id"`) cannot.
    async fn resume_stopped_session_shared_as(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        caller: ChatKey,
        expected_slug: Option<&str>,
        deadline: GatewayDeadline,
    ) -> Result<String> {
        let claims = {
            let guard = deadline.lock(&gateway).await?;
            Arc::clone(&guard.spawn_claims)
        };
        let _claim = tokio::time::timeout_at(deadline.expires_at.into(), claims.lock_for_sid(sid))
            .await
            .map_err(|_| GatewayRequestError::QueueDeadline)?;
        let plan = {
            let mut guard = deadline.lock(&gateway).await?;
            if guard.sessions.contains_key(sid) {
                return Ok(sid.to_string());
            }
            let (slug, cwd, meta) = guard.find_meta_for_sid(sid)?;
            if expected_slug.is_some_and(|expected| expected != slug) {
                anyhow::bail!(
                    "session {sid} does not belong to project {}",
                    expected_slug.unwrap_or_default()
                );
            }
            guard.plan_session_rebuild(&slug, cwd, &meta, &caller)?
        };
        if let Err(error) = deadline.ensure_vendor_phase_can_start() {
            gateway.lock().await.forget_principal(&plan.sid);
            return Err(error);
        }
        let thread = match Self::spawn_for_plan(&plan).await {
            Ok(thread) => thread,
            Err(error) => {
                gateway.lock().await.forget_principal(&plan.sid);
                return Err(GatewayRequestError::SessionResumeFailed(error.to_string()).into());
            }
        };
        let _admission = Self::claim_capacity_admission(&gateway).await;
        let exclusions = gateway
            .lock()
            .await
            .live_capacity_exclusions(&plan.sid, plan.parent_sid.as_deref());
        if let Err(error) = Self::ensure_live_capacity_shared(&gateway, &exclusions).await {
            Self::discard_uninstalled_thread(
                &gateway,
                &plan.sid,
                Arc::clone(&plan.adapter),
                &thread,
            )
            .await;
            return Err(GatewayRequestError::CapacityEvictionFailed(error.to_string()).into());
        }
        {
            let mut guard = gateway.lock().await;
            guard
                .apply_rebuilt_session(plan, thread, caller.clone(), true)
                .await?;
            guard.focus_session(&caller, sid);
        }
        Self::persist_latest_routing_shared(&gateway).await?;
        Ok(sid.to_string())
    }

    /// Find session metadata in O(1) after the first true catalog miss.
    fn find_meta_for_sid(&self, sid: &str) -> Result<(String, PathBuf, SessionMeta)> {
        let entry = self
            .session_catalog
            .find_or_load(sid, &self.projects)
            .ok_or_else(|| anyhow!("no meta.json found for session {sid}"))?;
        Ok((entry.project, entry.project_dir, entry.meta))
    }

    /// True when `sid` is currently in the live session map (spawned + tracked).
    /// A `false` result means the session was evicted for capacity, dropped by a
    /// daemon restart whose rebuild failed, or explicitly stopped — its
    /// `meta.json` may still exist on disk (see [`Self::project_slug_for_sid`]),
    /// making it resumable by sid.
    pub fn is_session_live(&self, sid: &str) -> bool {
        self.sessions.contains_key(sid)
    }

    /// Resolve the project slug that owns `sid`, whether it is currently live or
    /// a *stopped* session with an on-disk `meta.json`. Checks the live map
    /// first, then the O(1) catalog; a true catalog miss lazily probes project
    /// metadata paths and caches a successful result. Returns `None` only when
    /// the sid has neither a live session nor any `meta.json` — a genuinely
    /// unknown id. Unlike the capped history list the web rail loads, this
    /// always finds a stopped session's project.
    pub fn project_slug_for_sid(&self, sid: &str) -> Option<String> {
        if let Some(session) = self.sessions.get(sid) {
            return Some(session.project.clone());
        }
        self.find_meta_for_sid(sid).ok().map(|(slug, _, _)| slug)
    }

    /// Resolve a session id to the data a collector needs to tail its
    /// transcript (v0.8.7 W1 — cto `agent_read`). Returns the role
    /// (the `<bot>` segment of `.patele/chat/<bot>/turns.jsonl`) and the
    /// session's project slug + absolute working dir, or `None` for an
    /// unknown sid. Read-only: clones scalar fields under no `.await`, so a
    /// collect handler can call it cheaply while holding the gateway lock.
    pub fn session_resolve(&self, sid: &str) -> Option<SessionResolve> {
        let session = self.sessions.get(sid)?;
        let project_dir = self.projects.get(&session.project).cloned()?;
        Some(SessionResolve {
            sid: session.id.clone(),
            role: session.role.clone(),
            vendor: vendor_str(session.vendor).to_string(),
            project: session.project.clone(),
            project_dir,
        })
    }

    /// Like [`Self::session_resolve`], but a STOPPED session answers too — from
    /// its on-disk `meta.json`, exactly the fallback [`Self::project_slug_for_sid`]
    /// already grants the ACL gate. For READ-ONLY surfaces (the history endpoint):
    /// a transcript outlives the live map by design (`agent_stop` never purges
    /// `turns.jsonl`), so "stopped" must not read as "never existed". Drive
    /// surfaces (dispatch/steer/pane) keep the live-only resolver — a thread you
    /// can write to is exactly what a stopped session does not have.
    pub fn session_resolve_any(&self, sid: &str) -> Option<SessionResolve> {
        if let Some(live) = self.session_resolve(sid) {
            return Some(live);
        }
        let (slug, project_dir, meta) = self.find_meta_for_sid(sid).ok()?;
        Some(SessionResolve {
            sid: meta.sid.clone(),
            role: meta.role.clone(),
            vendor: vendor_str(meta.vendor).to_string(),
            project: slug,
            project_dir,
        })
    }

    /// Resolve a sid to its `(adapter, thread)` so the caller can query
    /// [`HarnessAdapter::thread_status`] (model + context-window usage for the
    /// web statusline bar) **after dropping the gateway lock**. Returns clones
    /// (the adapter is an `Arc`, the handle is cheap) for the same lock-drop
    /// discipline the history endpoint uses — `thread_status` does fs/transport
    /// I/O and must never run under the gateway mutex. `None` for an unknown
    /// sid (the handler's 404 gate). Sync, holds no `.await`.
    pub fn session_status_handle(
        &self,
        sid: &str,
    ) -> Option<(Arc<dyn HarnessAdapter + Send + Sync>, ThreadHandle)> {
        self.sessions
            .get(sid)
            .map(|s| (Arc::clone(&s.adapter), s.thread.clone()))
    }

    /// v0.9.0 W1 (F1) — authenticate a `session_*` caller by its `(sid, secret)`
    /// PRINCIPAL and return the resolved [`CallerCtx`] (sid + project slug +
    /// role). Generalizes the retired cto-only `(role, secret)` gate: a caller
    /// is authorized iff the live session named `sid` holds a secret equal
    /// (constant-time) to `presented_secret` — role plays no part in
    /// authorization (audit label only). The returned `slug` is the SERVER's
    /// view of the caller's project, so the gate overwrites any caller-supplied
    /// `_caller_slug` with it (a caller can only operate its OWN project). An
    /// empty secret always returns `None` (fail-closed): a pre-secret restored
    /// session or a forger with no secret can never authenticate. Read-only,
    /// holds no `.await`.
    ///
    /// HONEST SCOPE: this only RAISES THE BAR. Under the single-OS-uid
    /// full-trust model any agent can read another's `/proc/<pid>/environ`,
    /// files, or ptrace it and recover the secret, so this is best-effort
    /// defense-in-depth, NOT a hard boundary. Real isolation = per-agent OS
    /// user / sandbox (deferred). See `patele_core::session_secret`.
    pub fn verify_session_principal(&self, sid: &str, presented_secret: &str) -> Option<CallerCtx> {
        // Reads the principal REGISTRY, not the live map: a session's secret
        // is valid from the moment it is minted (the vendor uses it during
        // spawn), and only a live principal may invoke tools.
        let matched = self.principals.verify(sid, presented_secret)?;
        crate::principals::may_invoke_tools(matched.state).then(|| caller_ctx(matched))
    }

    /// The same credential check for a caller that is only ASKING WHICH TOOLS
    /// EXIST — `initialize` / `tools/list`.
    ///
    /// A spawning principal must pass here, because building the tool face is
    /// the entire reason the `Spawning` state exists: the vendor dials `/mcp`
    /// inside its own startup, before the session lands in the live map, and
    /// its MCP client fetches the list exactly once. Refusing it left the
    /// resolver with no caller to narrow by, so it degraded to the FULL face —
    /// and a `tools:"none"` child spent its whole life holding six tools it
    /// was never meant to see (measured 2026-08-31). Listing is not authority:
    /// [`Self::verify_session_principal`] still gates every `tools/call`.
    pub fn verify_session_principal_for_discovery(
        &self,
        sid: &str,
        presented_secret: &str,
    ) -> Option<CallerCtx> {
        self.principals
            .verify(sid, presented_secret)
            .map(caller_ctx)
    }

    /// A spawn that never became a session takes its credential with it. The
    /// `Spawning` state already withholds every authority except listing the
    /// tool face, so a leak is untidy rather than dangerous — but a secret for
    /// a session that does not exist has no reason to keep verifying.
    fn forget_principal(&mut self, sid: &str) {
        self.new_session_reservations.remove(sid);
        self.rebuild_reservations.remove(sid);
        self.delegation_spawn_reservations.remove(sid);
        self.principals.forget(sid);
    }

    async fn claim_capacity_admission(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = Arc::clone(&gateway.lock().await.capacity_admission_lock);
        lock.lock_owned().await
    }

    async fn discard_uninstalled_thread(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        adapter: Arc<dyn HarnessAdapter + Send + Sync>,
        thread: &ThreadHandle,
    ) {
        gateway.lock().await.forget_principal(sid);
        if let Err(error) = adapter.close_thread(thread).await {
            tracing::warn!(%sid, %error, "failed to close uninstalled vendor thread");
        }
    }

    /// Handle to the `(sid, secret)` registry, so a front door can verify a
    /// principal WITHOUT taking this gateway's lock. That independence is
    /// load-bearing, not an optimization: a spawn path may hold the gateway
    /// lock while the vendor it is spawning calls `/mcp` to build its tool
    /// face, and sharing one lock across both ends deadlocks the spawn (Pi,
    /// 2026-08-09: `/new` held the lock, the bridge's `fetch` waited for it,
    /// the child never read stdin, 30s timeout).
    pub fn principals(&self) -> Arc<crate::principals::SessionPrincipals> {
        Arc::clone(&self.principals)
    }

    /// v0.8.8 F1 — confirm a HITL-firing `sid` maps to a live tracked session,
    /// returning its canonical id for the approval prompt label ("session sX
    /// wants to run …"). The firing session reports its own sid via the
    /// `PATELE_CHAT_SID` pane env (post-dedup `(project, role)` is no longer a
    /// unique key, so the sid is the only safe identity). Returns `None` when
    /// the sid is not tracked (the prompt then falls back to a sid-less label).
    /// Read-only, holds no `.await`.
    pub fn session_sid_for(&self, sid: &str) -> Option<String> {
        self.sessions.get(sid).map(|s| s.id.clone())
    }

    /// v0.8.7 (FIX-1) — resolve the live reply target `(channel, chat_id)` for
    /// the session addressed by `sid`. This is the outbound addressing the IM
    /// `chat_send_file` / `interaction/ask` paths need so an agent the user is
    /// actively chatting with can push a file back to that same chat WITHOUT a
    /// prior `chat_register_bot` (the on-disk registry is only written by an
    /// explicit register, so the inbound spawn path never populates it).
    ///
    /// v0.8.8 F1 — keyed by `sid` (the firing session reports its own
    /// `PATELE_CHAT_SID`): post-dedup `(project, role)` is no longer unique, so
    /// resolving by sid is the only way to reach the SPECIFIC session's reply
    /// target. Resolves the session's `reply_to` (whoever last drove it) →
    /// `owner` fallback exactly like the private `pump_target` free fn.
    /// Returns `None` when the sid is not tracked (the caller then falls back to
    /// the on-disk `resolve_home_chat` registry). Read-only, holds no `.await`.
    pub fn reply_target_for(&self, sid: &str) -> Option<ReplyTarget> {
        let session = self.sessions.get(sid)?;
        Some(ReplyTarget::from_key(&pump_target(session)))
    }

    /// Create a session from the network API (W5b). Thin wrapper over
    /// `start_session`: the caller supplies the
    /// project + role + vendor + permission mode; the handle defaults to the
    /// role name (the established convention from `/new`). Returns the new
    /// `s{n}` id. The `owner` is a synthetic `web` chat key so replies route
    /// to the web console; an SSE handler then filters the outbound stream by
    /// `sid`. v0.8.8 F1 — always mints a NEW sid (sessions are sid-keyed, so a
    /// repeat call for the same `(project, role)` is a distinct session, NOT a
    /// reuse), consistent with `/new`.
    pub async fn create_session_api(
        &mut self,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
    ) -> Result<CreateSessionOutcome> {
        // Default protocol = stream-json (the薄/default channel); the REST
        // route uses `create_session_api_proto` to honor an explicit choice.
        self.create_session_api_proto(
            project,
            role,
            vendor,
            permission_mode,
            SessionProtocol::default(),
            // The non-proto wrapper is the admin/owner pool (tests + legacy
            // callers); the REST path uses `_proto` with the caller's identity.
            "web-api".to_string(),
        )
        .await
    }

    /// v0.8.11 E2 — like [`Self::create_session_api`] but with an explicit
    /// `protocol` (the REST `POST …/sessions` path threads the request's
    /// `protocol` field here; omitted → caller passes the default).
    pub async fn create_session_api_proto(
        &mut self,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        owner_id: String,
    ) -> Result<CreateSessionOutcome> {
        self.create_session_api_tuned(
            project,
            role,
            vendor,
            permission_mode,
            protocol,
            owner_id,
            SpawnTuning::default(),
        )
        .await
    }

    /// Like [`Self::create_session_api_proto`] with explicit model/effort.
    /// The execution host is resolved exclusively from the project catalog.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_session_api_tuned(
        &mut self,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        owner_id: String,
        tuning: SpawnTuning,
    ) -> Result<CreateSessionOutcome> {
        // v0.8.20 web↔IM convergence — a web session is OWNED by the caller's
        // identity (`user:<tenant>`, or `user:web-api` for the admin/owner): we
        // pass the web frontend chat (channel "web") here as `reply_to`, and
        // `start_session` derives the owner via `canonical_owner` (→ `user:<id>`),
        // so the same tenant's own IM bot sees it too. Delivery stays a web SSE
        // subscriber (channel "web", filtered by `sid` — the chat_id is
        // irrelevant to web delivery), so the reply routing is unchanged.
        let owner = ChatKey::new("web", &owner_id, &owner_id);
        // v0.8.8 F2 — handle 默认 = role;空 role(roleless)→ 空 handle,由
        // `start_session` 统一回退到 sid(避免空 handle 撞 @handle 路由)。
        let handle = role.clone();
        self.start_session(
            owner,
            project,
            vendor,
            role,
            handle,
            permission_mode,
            protocol,
            tuning,
        )
        .await
        .map(|o| CreateSessionOutcome { sid: o.id })
    }

    /// Lock-narrowed network creation path. Host probing and vendor startup run
    /// outside the registry mutex; the generated sid is installed only by the
    /// fenced apply phase.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_session_api_tuned_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        owner_id: String,
        tuning: SpawnTuning,
        deadline: GatewayDeadline,
    ) -> Result<CreateSessionOutcome> {
        let (host, wire_slug, root, proxy) = {
            let mut guard = deadline.lock(&gateway).await?;
            guard.ensure_project_loaded(&project);
            let (host, wire_slug) = guard.project_host_binding(&project)?;
            (
                host,
                wire_slug,
                guard.project_paths.as_ref().map(|paths| paths.root.clone()),
                guard.remote_host_proxy.clone(),
            )
        };
        let host_target = crate::remote_host::prepare_host_for_spawn(
            root.as_deref(),
            &host,
            &wire_slug,
            vendor,
            protocol,
            proxy.as_ref(),
        )
        .await?;
        let plan = {
            let mut guard = deadline.lock(&gateway).await?;
            let owner = ChatKey::new("web", &owner_id, &owner_id);
            let handle = role.clone();
            let mut plan = guard.plan_new_session(
                owner,
                project,
                vendor,
                role,
                handle,
                permission_mode,
                protocol,
                tuning,
            )?;
            plan.remote = host_target.remote;
            plan
        };
        if let Err(error) = deadline.ensure_vendor_phase_can_start() {
            gateway.lock().await.forget_principal(&plan.id);
            return Err(error);
        }
        let thread = match Self::spawn_for_new_session_plan(&plan).await {
            Ok(thread) => thread,
            Err(error) => {
                gateway.lock().await.forget_principal(&plan.id);
                return Err(error.into());
            }
        };
        let meta = Self::meta_for_new_session(&plan, &thread, None);
        let meta_cwd = plan.cwd.clone();
        let catalog = Arc::clone(&gateway.lock().await.session_catalog);
        let _admission = Self::claim_capacity_admission(&gateway).await;
        let exclusions = gateway
            .lock()
            .await
            .live_capacity_exclusions(&plan.id, plan.parent_sid.as_deref());
        if let Err(error) = Self::ensure_live_capacity_shared(&gateway, &exclusions).await {
            Self::discard_uninstalled_thread(
                &gateway,
                &plan.id,
                Arc::clone(&plan.adapter),
                &thread,
            )
            .await;
            return Err(GatewayRequestError::CapacityEvictionFailed(error.to_string()).into());
        }
        let outcome = gateway
            .lock()
            .await
            .apply_new_session(plan, thread, None, true, Some(meta.clone()))
            .await?;
        drop(_admission);
        Self::persist_prepared_session_meta(catalog, meta_cwd, meta).await;
        Self::persist_latest_routing_shared(&gateway).await?;
        Ok(CreateSessionOutcome { sid: outcome.id })
    }

    // ── session residency: idle release + capacity ceiling ──────────────────
    //
    // RESIDENCY is not the same axis as ACTIVITY. Activity says what a session
    // is DOING (`working|idle|stale|stuck`, resolved once in
    // `patele_core::stall::classify_session_activity`); residency says whether
    // patele is holding a vendor process for it right now. A session can be
    // idle and resident (a process sitting on a warm prompt cache), idle and
    // released (nothing running; the next message resumes it by sid), or
    // stopped (the user said so). Conflating the two is what made every
    // history row read as "working" on the surfaces that only had `"live"`.
    //
    // The policy is a two-level ladder, in this order of importance:
    //   1. IDLE RELEASE (primary) — a session nobody has spoken to for its
    //      harness's `sessions.idle_release_secs` window is released. The
    //      default window is 250 minutes; explicit per-harness overrides can
    //      tune the balance between continuity and resident memory.
    //   2. CAPACITY (secondary) — `sessions.max_live` still caps the burst
    //      case, evicting the least-recently-active eligible session at
    //      admission time.
    // Both funnel through ONE release core, so "released" means the same thing
    // and emits the same durable event whichever policy fired.

    fn sessions_config(&self) -> patele_core::SessionsConfig {
        if let Some(cfg) = &self.sessions_config_override {
            return cfg.clone();
        }
        self.config
            .as_ref()
            .and_then(|c| c.get().ok())
            .map(|cfg| cfg.sessions.clone())
            .unwrap_or_default()
    }

    /// Override the daemon-wide residency policy. Production reads the hot
    /// config; deterministic tests use this to make release cheap to exercise.
    pub fn set_sessions_config(&mut self, cfg: patele_core::SessionsConfig) {
        self.sessions_config_override = Some(cfg);
    }

    /// Override the mid-turn heartbeat cadence. Production keeps
    /// `TURN_HEARTBEAT_INTERVAL`; tests shrink it so a heartbeat is
    /// observable without sleeping through a real minute.
    pub fn set_turn_heartbeat_interval(&mut self, interval: std::time::Duration) {
        self.turn_heartbeat_interval = interval;
    }

    /// Build the exclusion set for a session admission: the admitted sid plus
    /// its live parent chain. The bounded/cycle-safe walk is defensive against
    /// corrupt in-memory lineage and deliberately independent of max_depth.
    fn live_capacity_exclusions(&self, sid: &str, parent_sid: Option<&str>) -> Vec<String> {
        let mut out = vec![sid.to_string()];
        let mut seen = HashSet::from([sid.to_string()]);
        let mut current = parent_sid.map(str::to_string);
        for _ in 0..64 {
            let Some(current_sid) = current else {
                break;
            };
            if !seen.insert(current_sid.clone()) {
                break;
            }
            out.push(current_sid.clone());
            current = self
                .sessions
                .get(&current_sid)
                .and_then(|session| session.parent_sid.clone());
        }
        out
    }

    /// Append the durable progress event and broadcast its live lifecycle twin
    /// from the same call site so state and web surfaces cannot drift.
    fn emit_session_evicted(&self, sid: &str, slug: &str, reason: ReleaseReason) {
        if let Some(paths) = self.project_paths.as_ref() {
            let event = patele_harness::execution::progress_bridge::build_session_evicted_event(
                sid,
                reason.as_str(),
            );
            let path = paths.progress_jsonl(slug);
            let sid = sid.to_string();
            let slug = slug.to_string();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = patele_core::progress::append_event(&path, &event) {
                    tracing::warn!(%sid, %slug, %error,
                        "patele-im: failed to append session eviction progress event");
                }
            });
        }
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!("session-evicted-{sid}"),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: format!("session evicted: {sid}"),
            kind: GatewayEventKind::SessionLifecycle {
                state: "evicted".to_string(),
                reason: reason.as_str().to_string(),
            },
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: Some(slug.to_string()),
        });
    }

    /// One in-memory snapshot row per resident session — the SINGLE input both
    /// residency policies rank over, so idle release and capacity eviction can
    /// never disagree about what a session is doing. Everything here is a
    /// cheap peek (no I/O, no adapter round-trip) except `last_active`, which
    /// is the catalog's copy of `meta.json` (already in memory).
    async fn residency_snapshot(&self) -> Vec<ResidencySnapshot> {
        let now = Instant::now();
        self.sessions
            .values()
            .map(|session| {
                let turn_in_flight = session
                    .turn_started_at
                    .lock()
                    .map(|started| started.is_some())
                    .unwrap_or(true);
                // The idle clock runs from the LATER of "installed in the live
                // map" and "last pump event": a session resumed a second ago
                // has no events yet and must not read as ancient.
                let last_event = session.last_event_at.lock().ok().and_then(|g| *g);
                let floor = last_event.map_or(session.resident_since, |event| {
                    event.max(session.resident_since)
                });
                ResidencySnapshot {
                    sid: session.id.clone(),
                    generation: session.generation,
                    vendor: vendor_str(session.vendor).to_string(),
                    adapter: Arc::clone(&session.adapter),
                    thread: session.thread.clone(),
                    turn_in_flight,
                    last_active: self.session_last_active(session),
                    idle_for: now.saturating_duration_since(floor),
                }
            })
            .collect()
    }

    /// Fence one sid OUT of the live map without touching chat focus routes.
    ///
    /// Releasing a session is NOT the same as ending it: the chat that was
    /// driving it keeps pointing at it, and the next message resumes THAT sid
    /// (`cold_resume_absent_sid`). Dropping the route here is what used to
    /// make a capacity eviction silently mint a brand-new session on the
    /// chat's next plain message — the context the user was mid-way through
    /// was still on disk, and nothing ever went back to it. Only an EXPLICIT
    /// stop drops routes ([`Self::stop_session`]).
    ///
    /// Returns what the caller must close AFTER dropping the lock, or `None`
    /// when the entry changed generation underneath us (a replacement is a
    /// different session and gets ranked afresh).
    fn fence_out_session(
        &mut self,
        sid: &str,
        generation: u64,
    ) -> Option<(String, Arc<dyn HarnessAdapter + Send + Sync>, ThreadHandle)> {
        let session = self.sessions.get(sid)?.clone();
        if session.generation != generation {
            return None;
        }
        self.principals.forget(sid);
        if let Some(pump) = self.event_pumps.remove(sid) {
            pump.abort();
        }
        let removed = self.sessions.remove(sid);
        if removed
            .as_ref()
            .is_none_or(|current| current.generation != generation)
        {
            return None;
        }
        Some((
            session.project.clone(),
            Arc::clone(&session.adapter),
            session.thread.clone(),
        ))
    }

    /// Release one resident session (lock-narrowed): fence it out under the
    /// lock, close the vendor thread outside it, re-persist routing, then emit
    /// the durable + live eviction pair. `true` when the session was actually
    /// released. Shared by BOTH residency policies.
    async fn release_session_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        generation: u64,
        reason: ReleaseReason,
    ) -> Result<bool> {
        let fenced = {
            let mut guard = gateway.lock().await;
            guard.fence_out_session(sid, generation)
        };
        let Some((slug, adapter, thread)) = fenced else {
            return Ok(false);
        };
        Self::finish_release_shared(gateway, sid, slug, adapter, thread, reason).await?;
        Ok(true)
    }

    /// The part of a release after the session is fenced out of the live map:
    /// every caller (both residency policies and an account switch) ends a
    /// process the same way.
    async fn finish_release_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        slug: String,
        adapter: Arc<dyn HarnessAdapter + Send + Sync>,
        thread: ThreadHandle,
        reason: ReleaseReason,
    ) -> Result<()> {
        // Graceful vendor close is the slow half and never occupies the
        // registry lock. The entry is already fenced out, so new work cannot
        // race onto the retiring handle.
        if let Err(error) = adapter.close_thread(&thread).await {
            tracing::warn!(%sid, %error, reason = reason.as_str(), "session release close failed");
        }
        // The process is gone: a boundary it held open can no longer be
        // continued, so whatever it left bound is answered now.
        Self::settle_stranded_delegations_shared(Arc::clone(gateway), sid.to_string()).await;
        Self::persist_latest_routing_shared(gateway).await?;
        gateway
            .lock()
            .await
            .emit_session_evicted(sid, &slug, reason);
        tracing::info!(sid, %slug, reason = reason.as_str(), "patele-im: released session");
        Ok(())
    }

    /// Ensure one more session can be admitted. Capacity never rejects a
    /// creation/revival: eligible sessions are gracefully released LRU-first;
    /// if every resident session is protected, admission proceeds over cap.
    async fn ensure_live_capacity(&mut self, exclude: &[String]) {
        let configured = self.sessions_config().max_live;
        let max_live = configured.max(1) as usize;
        if configured == 0 {
            tracing::warn!(
                "patele-im: sessions.max_live=0 cannot admit a session; treating it as 1"
            );
        }
        let excluded: HashSet<String> = exclude.iter().cloned().collect();

        while self.sessions.len() >= max_live {
            let snapshot = self.residency_snapshot().await;
            let candidates =
                live_capacity_candidates(&snapshot, &outliving_task_sids(&snapshot).await);
            let Some(candidate_sid) = select_live_capacity_eviction(&candidates, &excluded) else {
                tracing::warn!(
                    live = self.sessions.len(),
                    max_live,
                    excluded = ?excluded,
                    "patele-im: live-session capacity has no eligible eviction candidate; admitting over cap"
                );
                break;
            };
            let Some(generation) = snapshot
                .iter()
                .find(|row| row.sid == candidate_sid)
                .map(|row| row.generation)
            else {
                break;
            };
            let Some((slug, adapter, thread)) = self.fence_out_session(&candidate_sid, generation)
            else {
                tracing::warn!(sid = %candidate_sid,
                    "patele-im: capacity eviction left candidate live; admitting over cap");
                break;
            };
            if let Err(error) = adapter.close_thread(&thread).await {
                tracing::warn!(sid = %candidate_sid, %error,
                    "patele-im: capacity eviction close reported an error");
            }
            if let Err(error) = self.persist_routing() {
                tracing::warn!(sid = %candidate_sid, %error,
                    "patele-im: failed to persist routing after capacity eviction");
            }
            self.emit_session_evicted(&candidate_sid, &slug, ReleaseReason::Capacity);
            tracing::info!(
                sid = %candidate_sid,
                %slug,
                reason = "capacity",
                max_live,
                "patele-im: gracefully released live session"
            );
        }
    }

    async fn ensure_live_capacity_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        exclude: &[String],
    ) -> Result<()> {
        let excluded: HashSet<String> = exclude.iter().cloned().collect();
        loop {
            let snapshot = {
                let guard = gateway.lock().await;
                let configured = guard.sessions_config().max_live;
                let max_live = configured.max(1) as usize;
                if guard.sessions.len() < max_live {
                    return Ok(());
                }
                guard.residency_snapshot().await
            };
            let candidates =
                live_capacity_candidates(&snapshot, &outliving_task_sids(&snapshot).await);
            let Some(sid) = select_live_capacity_eviction(&candidates, &excluded) else {
                tracing::warn!(
                    live = snapshot.len(),
                    "patele-im: no eligible capacity victim; admitting over cap"
                );
                return Ok(());
            };
            let generation = snapshot
                .iter()
                .find(|row| row.sid == sid)
                .map(|row| row.generation)
                .unwrap_or_default();
            // A replacement gets a new generation and is ranked afresh on the
            // next loop rather than stopped stale.
            Self::release_session_shared(gateway, &sid, generation, ReleaseReason::Capacity)
                .await?;
        }
    }

    // ── idle release (the primary residency policy) ─────────────────────────

    /// How often the idle-release sweeper wakes. The TTL it enforces is on the
    /// order of minutes-to-hours, so a minute of granularity costs nothing and
    /// keeps the daemon's idle wakeups to one per minute.
    const IDLE_RELEASE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

    /// The idle-release sweeper: releases the vendor process of every resident
    /// session that has been idle past its harness's TTL. Runs for the
    /// daemon's whole life, next to the body watcher. Never returns.
    ///
    /// This is NOT a content decision loop (`daemon 无自主内容决策循环`): it
    /// produces no work, selects no task and sends nothing to any model — it
    /// only lets go of an OS process whose session is untouched and resumes by
    /// sid on the next message.
    pub async fn run_idle_release_sweeper(gateway: Arc<tokio::sync::Mutex<Self>>) {
        let mut ticker = tokio::time::interval(Self::IDLE_RELEASE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            Self::idle_release_tick(&gateway).await;
        }
    }

    /// One idle-release pass. Public so a test can drive it deterministically
    /// instead of waiting out a real interval. Returns the released sids.
    ///
    /// Eligibility (ALL required): no turn in flight, no outstanding HITL
    /// approval, no turn-OUTLIVING background task (a background shell /
    /// workflow / async agent is real work the session's process is still
    /// carrying — the same `RunningTask::outlives_turn` authority the status
    /// surfaces use), and an idle clock past the harness's TTL.
    pub async fn idle_release_tick(gateway: &Arc<tokio::sync::Mutex<Self>>) -> Vec<String> {
        let (snapshot, config) = {
            let guard = gateway.lock().await;
            (guard.residency_snapshot().await, guard.sessions_config())
        };
        let idle_ripe = |row: &ResidencySnapshot| {
            config
                .idle_release_for(&row.vendor)
                .is_some_and(|ttl| row.idle_for >= ttl)
        };
        // Candidates first (cheap, in-memory), so the adapter round-trip below
        // is paid only for sessions that are otherwise ready to be released.
        let ripe: Vec<&ResidencySnapshot> = snapshot
            .iter()
            .filter(|row| !row.turn_in_flight)
            .filter(|row| idle_ripe(row))
            .collect();
        if ripe.is_empty() {
            return Vec::new();
        }
        let mut released = Vec::new();
        for row in ripe {
            // Per session: one release that panics must not skip every
            // session after it on every pass.
            let freed = crate::supervise::contain_panic("idle-release sweeper", &row.sid, async {
                // Off the lock: the vendor's own answer to "is background work
                // still running here".
                if row
                    .adapter
                    .running_tasks(&row.thread)
                    .await
                    .iter()
                    .any(|task| task.outlives_turn())
                {
                    return false;
                }
                match Self::release_session_shared(
                    gateway,
                    &row.sid,
                    row.generation,
                    ReleaseReason::Idle,
                )
                .await
                {
                    Ok(released) => released,
                    Err(error) => {
                        tracing::warn!(
                            sid = %row.sid,
                            %error,
                            reason = ReleaseReason::Idle.as_str(),
                            "patele-im: session release failed"
                        );
                        false
                    }
                }
            })
            .await;
            if freed == Some(true) {
                released.push(row.sid.clone());
            }
        }
        released
    }

    /// Test seam: shorten the replay grace so a held boundary settles within a
    /// test's patience instead of [`REPLAY_GRACE`].
    #[cfg(test)]
    pub(crate) fn set_replay_grace_for_tests(&mut self, grace: std::time::Duration) {
        self.replay_grace = grace;
    }

    /// Test seam: pretend `sid` has been resident and silent for `by`, so an
    /// idle-release pass can be exercised without sleeping through a real TTL.
    #[cfg(test)]
    pub(crate) fn backdate_residency_for_tests(&mut self, sid: &str, by: std::time::Duration) {
        if let Some(session) = self.sessions.get_mut(sid) {
            session.resident_since -= by;
            if let Ok(mut last) = session.last_event_at.lock() {
                *last = last.map(|event| event - by);
            }
        }
    }

    /// Test seam: close `sid`'s in-flight turn, exactly as the pump does on a
    /// canonical `TurnCompleted`. Test doubles that emit no turn boundary would
    /// otherwise leave every session looking permanently mid-turn.
    #[cfg(test)]
    pub(crate) fn settle_turn_for_tests(&self, sid: &str) {
        if let Some(session) = self.sessions.get(sid) {
            if let Ok(mut started) = session.turn_started_at.lock() {
                *started = None;
            }
        }
    }

    // ── delegation (v0.9.0 W2 — F2/F5/F7) ──────────────────────────────────

    /// The active delegation guardrail posture (hot-reloaded config, else the
    /// documented defaults). Zero-config runs safely.
    fn delegation_config(&self) -> patele_core::DelegationConfig {
        if let Some(cfg) = &self.delegation_config_override {
            return cfg.clone();
        }
        self.config
            .as_ref()
            .and_then(|c| c.get().ok())
            .map(|cfg| cfg.delegation.clone())
            .unwrap_or_default()
    }

    /// Everything the MCP tool-face resolver needs about one session, in ONE
    /// lock hold: what it was hired with, whether it is a root, the delegation
    /// depth cap in force, whether a chat can still reach it, and whether
    /// patele can push a completion notification to it. Asked here rather than
    /// through five separate accessors so the facts can never describe two
    /// different moments. NO `meta.json` read (see [`SessionFaceContext`]).
    /// Read-only, holds no `.await`.
    pub fn session_face_context(&self, sid: &str) -> Option<SessionFaceContext> {
        let facts = self.principals.facts(sid)?;
        Some(SessionFaceContext {
            tool_face: facts.tool_face,
            is_root: facts.parent_sid.is_none(),
            max_depth: self.delegation_config().max_depth,
            has_reply_target: self.reply_target_for(sid).is_some(),
            pushable: !self.is_external_node(sid),
        })
    }

    /// v0.9.0 W2 (F5) — set the delegation guardrail posture programmatically
    /// (overrides `config.yaml`). Prod leaves this unset; tests use it to
    /// exercise the guardrails with tiny limits.
    pub fn set_delegation_config(&mut self, cfg: patele_core::DelegationConfig) {
        self.delegation_config_override = Some(cfg);
    }

    /// v0.9.0 W2 (F5) — true when the vendor's trailing-24h project cost has
    /// reached its configured budget cap (the Ambient delegation budget gate,
    /// applied on both spawn + dispatch). No `project_paths` / no cap configured
    /// / a vendor with no price table (acp/pi/pi) → `false` (inert),
    /// so the count guardrails are those vendors' only ceiling.
    pub(crate) fn delegation_budget_exceeded(&self, slug: &str, vendor: AgentVendor) -> bool {
        let Some(paths) = self.project_paths.as_ref() else {
            return false;
        };
        let Some(cap) = crate::delegation::project_vendor_budget_cap(paths, slug, vendor) else {
            return false;
        };
        self.progress_projection
            .as_ref()
            .map(|projection| {
                projection
                    .cost_summary(slug)
                    .cost_24h_by_vendor
                    .get(crate::delegation::vendor_key(vendor))
                    .copied()
                    .unwrap_or(0.0)
                    >= cap
            })
            .unwrap_or(false)
    }

    /// v0.9.0 W2 (F5) — count a parent's ACTIVE (live-map) direct children.
    /// Pure live-map scan (no meta read): a stopped child is already out of the
    /// map, so this is exactly the "active direct children" the `max_children`
    /// guardrail caps. Honest scope: an idle-released child is also out of the
    /// map, so this can under-count — an anti-runaway ceiling, not an exact
    /// census.
    pub(crate) fn count_active_children(&self, parent_sid: &str) -> u32 {
        self.sessions
            .values()
            .filter(|s| s.parent_sid.as_deref() == Some(parent_sid))
            .count() as u32
    }

    /// v0.9.0 W2 (F5) — count ALL active (live-map) delegated sessions in one
    /// project (any non-`None` `parent_sid`) — the `max_delegated` runaway
    /// ceiling. Same honest live-map scope as [`Self::count_active_children`].
    pub(crate) fn count_active_delegated(&self, project: &str) -> u32 {
        self.sessions
            .values()
            .filter(|s| s.project == project && s.parent_sid.is_some())
            .count() as u32
    }

    /// v0.9.0 W2 (F2) — walk `sid`'s ancestor chain (via the live map's
    /// `parent_sid`) up to `delegation.max_depth + 1` steps, returning the set
    /// of ancestor sids (INCLUDING `sid` itself). Used by the dispatch cycle
    /// guard (target ∈ ancestors → reject) and the stop-descendant check.
    pub(crate) fn ancestor_chain(&self, sid: &str) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        let mut cur = Some(sid.to_string());
        // Bound the walk so a corrupt cycle in the map can never spin forever.
        let cap = (self.delegation_config().max_depth as usize)
            .saturating_add(2)
            .min(64);
        for _ in 0..=cap {
            let Some(c) = cur else { break };
            if !out.insert(c.clone()) {
                break;
            }
            cur = self.sessions.get(&c).and_then(|s| s.parent_sid.clone());
        }
        out
    }

    /// v0.10.1 — does `sid`'s lineage reach `ancestor`, i.e. is `sid` one of
    /// the sessions `ancestor` (transitively) delegated? The live map is the
    /// hot path, with the durable `meta.json` parent link as the fallback for a
    /// rung the live map lost (a middle child evicted for capacity, a rebuild
    /// that failed): without it a capacity eviction would silently reclassify a
    /// real grandchild as an unrelated peer. Bounded by the same depth cap as
    /// [`Self::ancestor_chain`].
    pub(crate) fn lineage_reaches(&self, sid: &str, ancestor: &str) -> bool {
        if sid == ancestor {
            return false;
        }
        let cap = (self.delegation_config().max_depth as usize)
            .saturating_add(2)
            .min(64);
        let mut seen = std::collections::HashSet::new();
        let mut cur = Some(sid.to_string());
        for _ in 0..=cap {
            let Some(c) = cur else { return false };
            if !seen.insert(c.clone()) {
                return false;
            }
            let parent = match self.sessions.get(&c) {
                Some(s) => s.parent_sid.clone(),
                None => self
                    .find_meta_for_sid(&c)
                    .ok()
                    .and_then(|(_, _, meta)| meta.parent_sid.clone()),
            };
            match parent {
                Some(p) if p == ancestor => return true,
                other => cur = other,
            }
        }
        false
    }

    /// v0.9.0 W2 (F2) — append one `delegation_*` event to the project's
    /// `progress.jsonl` (the state SoT; schema owned by `progress_bridge`).
    /// Best-effort: a write failure only warns, never blocks the delegation.
    ///
    /// v0.9.0 W4 (F4) — ALSO broadcasts a [`GatewayEventKind::Delegation`]
    /// (the live-fan-out twin for the team view's global SSE,
    /// `GET /api/v1/agents/events`) at this SAME call site, so every
    /// `delegation_*` progress point and every `Delegation` broadcast stay in
    /// lockstep by construction (one helper, not one per call site). The
    /// broadcast fires independent of `self.project_paths` (unlike the
    /// progress-file write below) since it has no filesystem dependency —
    /// tests that never wire project paths still observe it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_delegation_progress(
        &self,
        slug: &str,
        event: &str,
        parent_sid: &str,
        child_sid: &str,
        vendor: AgentVendor,
        host: &str,
        turn: Option<&str>,
        title: Option<&str>,
        reason: Option<&str>,
    ) {
        let emitter = self.delegation_progress_emitter();
        let record = DelegationProgressRecord {
            slug: slug.to_string(),
            event: event.to_string(),
            parent_sid: parent_sid.to_string(),
            child_sid: child_sid.to_string(),
            vendor,
            host: host.to_string(),
            turn: turn.map(str::to_string),
            title: title.map(str::to_string),
            reason: reason.map(str::to_string),
        };
        emitter.broadcast(record.clone());
        tokio::spawn(async move { emitter.append(&record).await });
    }

    fn delegation_progress_emitter(&self) -> DelegationProgressEmitter {
        DelegationProgressEmitter {
            progress_root: self.project_paths.clone(),
            event_sink: self.event_sink.clone(),
            events_broadcast: self.events_broadcast.clone(),
        }
    }

    /// v0.9.0 W2 (F2/F5) — the delegation-aware spawn `agent` routes
    /// through. Mirrors `create_session_api_on_host` but (a) links the
    /// child to its `parent` (parent_sid/depth/spawned_by_role/title +
    /// `trigger="session_spawn"`), (b) enforces the F5 guardrails on an Ambient
    /// (agent-initiated) spawn BEFORE any side effect — emitting
    /// `delegation_denied{reason}` + a readable error on rejection, and (c)
    /// emits `delegation_spawned` on success. `parent = None` (Admin/human) is
    /// unrestricted (still tagged `trigger="session_spawn"`, still a root:
    /// depth 0, no parent link). Called UNDER the gateway lock (like every
    /// `create_session_*`) so the guardrail counts + insert are consistent.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_delegated_session(
        &mut self,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        owner_id: String,
        tuning: SpawnTuning,
        parent: Option<DelegationParent>,
        title: Option<String>,
    ) -> Result<CreateSessionOutcome> {
        let (host, wire_slug) = self.project_host_binding(&project)?;
        // ---- F5 guardrails (Ambient spawn with a real parent only) ----
        let (parent_sid, spawned_by_role, child_depth) = if let Some(p) = &parent {
            let cfg = self.delegation_config();
            let child_depth = p.depth.saturating_add(1);
            let deny = |me: &Self, reason: crate::delegation::DenyReason, msg: String| {
                me.emit_delegation_progress(
                    &project,
                    patele_harness::execution::progress_bridge::DELEGATION_DENIED,
                    &p.sid,
                    "",
                    vendor,
                    &host,
                    None,
                    title.as_deref(),
                    Some(reason.tag()),
                );
                anyhow!("{msg}")
            };
            if child_depth > cfg.max_depth {
                return Err(deny(
                    self,
                    crate::delegation::DenyReason::Depth,
                    format!(
                        "delegation denied: depth limit reached (child would be depth {child_depth} > delegation.max_depth {})",
                        cfg.max_depth
                    ),
                ));
            }
            let children = self.count_active_children(&p.sid);
            if children >= cfg.max_children {
                return Err(deny(
                    self,
                    crate::delegation::DenyReason::Children,
                    format!(
                        "delegation denied: fan-out limit reached (parent {} already has {children} active children ≥ delegation.max_children {})",
                        p.sid, cfg.max_children
                    ),
                ));
            }
            let delegated = self.count_active_delegated(&project);
            if delegated >= cfg.max_delegated {
                return Err(deny(
                    self,
                    crate::delegation::DenyReason::Delegated,
                    format!(
                        "delegation denied: project delegation ceiling reached ({delegated} active delegated sessions ≥ delegation.max_delegated {})",
                        cfg.max_delegated
                    ),
                ));
            }
            {
                if self.delegation_budget_exceeded(&project, vendor) {
                    return Err(deny(
                        self,
                        crate::delegation::DenyReason::Budget,
                        format!(
                            "delegation denied: vendor `{}` has reached its 24h budget for project `{project}` (adjust budgets or wait for the window to slide / choose another vendor)",
                            crate::delegation::vendor_key(vendor)
                        ),
                    ));
                }
            }
            (Some(p.sid.clone()), Some(p.role.clone()), child_depth)
        } else {
            (None, None, 0)
        };

        // ---- spawn (mirrors start_session: gate host → plan → spawn → apply) ----
        let host_target = crate::remote_host::prepare_host_for_spawn(
            self.project_paths.as_ref().map(|p| p.root.as_path()),
            &host,
            &wire_slug,
            vendor,
            protocol,
            self.remote_host_proxy.as_ref(),
        )
        .await?;
        let host = host_target.host.clone();
        // DELIVERY only — ownership comes from `plan_new_session` (the project
        // principal). A delegated spawn has no frontend of its own (its caller
        // is an agent, not a human chat), so a tenant project's answers must
        // land in THAT tenant's web console rather than the caller's.
        let reply_to = self
            .tenant_project_owner_reply_target(&project)
            .unwrap_or_else(|| ChatKey::new("web", &owner_id, &owner_id));
        let handle = role.clone();
        let mut plan = self.plan_new_session(
            reply_to,
            project.clone(),
            vendor,
            role,
            handle,
            permission_mode,
            protocol,
            tuning,
        )?;
        plan.remote = host_target.remote;
        plan.parent_sid = parent_sid.clone();
        plan.spawned_by_role = spawned_by_role;
        plan.delegation_depth = child_depth;
        plan.title = title.clone();
        self.restamp_plan_principal(&plan);
        let child_sid = plan.id.clone();
        let thread = match Self::spawn_for_new_session_plan(&plan).await {
            Ok(thread) => thread,
            Err(err) => {
                self.forget_principal(&plan.id);
                return Err(err.into());
            }
        };
        let outcome = self
            .apply_new_session(plan, thread, Some("session_spawn"), false, None)
            .await?;
        self.drain_and_dispatch_pending_turns(&outcome.id).await;

        // ---- delegation_spawned (only when it IS a delegation) ----
        if let Some(psid) = &parent_sid {
            self.emit_delegation_progress(
                &project,
                patele_harness::execution::progress_bridge::DELEGATION_SPAWNED,
                psid,
                &child_sid,
                vendor,
                &host,
                None,
                title.as_deref(),
                None,
            );
        }
        Ok(CreateSessionOutcome { sid: outcome.id })
    }

    /// Shared-handle delegation spawn. The guardrail snapshot and plan/apply
    /// sections are short; host probing and vendor startup are concurrent
    /// across independent MCP calls.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_delegated_session_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        project: String,
        role: String,
        vendor: AgentVendor,
        permission_mode: PermissionMode,
        protocol: SessionProtocol,
        owner_id: String,
        tuning: SpawnTuning,
        parent: Option<DelegationParent>,
        title: Option<String>,
        tool_face: Option<String>,
        deadline: GatewayDeadline,
    ) -> Result<CreateSessionOutcome> {
        let (host, wire_slug, root, proxy) = {
            let mut guard = deadline.lock(&gateway).await?;
            guard.ensure_project_loaded(&project);
            let (host, wire_slug) = guard.project_host_binding(&project)?;
            (
                host,
                wire_slug,
                guard.project_paths.as_ref().map(|paths| paths.root.clone()),
                guard.remote_host_proxy.clone(),
            )
        };
        let host_target = crate::remote_host::prepare_host_for_spawn(
            root.as_deref(),
            &host,
            &wire_slug,
            vendor,
            protocol,
            proxy.as_ref(),
        )
        .await?;
        let host = host_target.host.clone();
        let plan = {
            let mut guard = deadline.lock(&gateway).await?;
            let (parent_sid, spawned_by_role, child_depth) = if let Some(p) = &parent {
                let cfg = guard.delegation_config();
                let child_depth = p.depth.saturating_add(1);
                let deny =
                    |guard: &Self, reason: crate::delegation::DenyReason, message: String| {
                        guard.emit_delegation_progress(
                            &project,
                            patele_harness::execution::progress_bridge::DELEGATION_DENIED,
                            &p.sid,
                            "",
                            vendor,
                            &host,
                            None,
                            title.as_deref(),
                            Some(reason.tag()),
                        );
                        anyhow!(message)
                    };
                if child_depth > cfg.max_depth {
                    return Err(deny(
                        &guard,
                        crate::delegation::DenyReason::Depth,
                        format!(
                            "delegation denied: depth limit reached (child would be depth {child_depth} > delegation.max_depth {})",
                            cfg.max_depth
                        ),
                    ));
                }
                let reserved_children = guard
                    .delegation_spawn_reservations
                    .values()
                    .filter(|reservation| reservation.parent_sid == p.sid)
                    .count() as u32;
                let children = guard
                    .count_active_children(&p.sid)
                    .saturating_add(reserved_children);
                if children >= cfg.max_children {
                    return Err(deny(
                        &guard,
                        crate::delegation::DenyReason::Children,
                        format!(
                            "delegation denied: fan-out limit reached (parent {} already has {children} active children, including {reserved_children} starting ≥ delegation.max_children {})",
                            p.sid, cfg.max_children
                        ),
                    ));
                }
                let reserved_delegated = guard
                    .delegation_spawn_reservations
                    .values()
                    .filter(|reservation| reservation.project == project)
                    .count() as u32;
                let delegated = guard
                    .count_active_delegated(&project)
                    .saturating_add(reserved_delegated);
                if delegated >= cfg.max_delegated {
                    return Err(deny(
                        &guard,
                        crate::delegation::DenyReason::Delegated,
                        format!(
                            "delegation denied: project delegation ceiling reached ({delegated} active delegated sessions, including {reserved_delegated} starting ≥ delegation.max_delegated {})",
                            cfg.max_delegated
                        ),
                    ));
                }
                if guard.delegation_budget_exceeded(&project, vendor) {
                    return Err(deny(
                        &guard,
                        crate::delegation::DenyReason::Budget,
                        format!(
                            "delegation denied: vendor `{}` has reached its 24h budget for project `{project}` (adjust budgets or wait for the window to slide / choose another vendor)",
                            crate::delegation::vendor_key(vendor)
                        ),
                    ));
                }
                (Some(p.sid.clone()), Some(p.role.clone()), child_depth)
            } else {
                (None, None, 0)
            };
            let reply_to = guard
                .tenant_project_owner_reply_target(&project)
                .unwrap_or_else(|| ChatKey::new("web", &owner_id, &owner_id));
            let handle = role.clone();
            let mut plan = guard.plan_new_session(
                reply_to,
                project.clone(),
                vendor,
                role,
                handle,
                permission_mode,
                protocol,
                tuning,
            )?;
            plan.remote = host_target.remote;
            plan.parent_sid = parent_sid.clone();
            plan.spawned_by_role = spawned_by_role;
            plan.delegation_depth = child_depth;
            plan.title = title.clone();
            plan.tool_face = tool_face;
            guard.restamp_plan_principal(&plan);
            if let Some(parent_sid) = plan.parent_sid.clone() {
                guard.delegation_spawn_reservations.insert(
                    plan.id.clone(),
                    DelegationSpawnReservation {
                        project: project.clone(),
                        parent_sid,
                    },
                );
            }
            plan
        };
        let parent_sid = plan.parent_sid.clone();
        let child_sid = plan.id.clone();
        if let Err(error) = deadline.ensure_vendor_phase_can_start() {
            gateway.lock().await.forget_principal(&plan.id);
            return Err(error);
        }
        let thread = match Self::spawn_for_new_session_plan(&plan).await {
            Ok(thread) => thread,
            Err(error) => {
                gateway.lock().await.forget_principal(&plan.id);
                return Err(error.into());
            }
        };
        let meta = Self::meta_for_new_session(&plan, &thread, Some("session_spawn"));
        let meta_cwd = plan.cwd.clone();
        let catalog = Arc::clone(&gateway.lock().await.session_catalog);
        let _admission = Self::claim_capacity_admission(&gateway).await;
        let exclusions = gateway
            .lock()
            .await
            .live_capacity_exclusions(&plan.id, plan.parent_sid.as_deref());
        if let Err(error) = Self::ensure_live_capacity_shared(&gateway, &exclusions).await {
            Self::discard_uninstalled_thread(
                &gateway,
                &plan.id,
                Arc::clone(&plan.adapter),
                &thread,
            )
            .await;
            return Err(GatewayRequestError::CapacityEvictionFailed(error.to_string()).into());
        }
        let outcome = gateway
            .lock()
            .await
            .apply_new_session(
                plan,
                thread,
                Some("session_spawn"),
                true,
                Some(meta.clone()),
            )
            .await?;
        drop(_admission);
        Self::persist_prepared_session_meta(catalog, meta_cwd, meta).await;
        Self::persist_latest_routing_shared(&gateway).await?;
        if let Some(parent_sid) = parent_sid {
            gateway.lock().await.emit_delegation_progress(
                &project,
                patele_harness::execution::progress_bridge::DELEGATION_SPAWNED,
                &parent_sid,
                &child_sid,
                vendor,
                &host,
                None,
                title.as_deref(),
                None,
            );
        }
        Ok(CreateSessionOutcome { sid: outcome.id })
    }

    /// v0.9.0 W2 (F7) — idempotent-spawn replay: return the recorded response
    /// body for `(project, key)` if this key already spawned within the TTL
    /// (zero side effects), else `None`.
    pub fn spawn_idem_replay(&mut self, project: &str, key: &str) -> Option<String> {
        self.spawn_idem
            .get(&crate::delegation::IdemCache::scoped(project, key))
    }

    /// v0.9.0 W2 (F7) — record a successful spawn's response body under
    /// `(project, key)` so a client retry replays it instead of double-spawning.
    pub fn spawn_idem_record(&mut self, project: &str, key: &str, body: &str) {
        self.spawn_idem.put(
            crate::delegation::IdemCache::scoped(project, key),
            body.to_string(),
        );
    }

    /// v0.9.0 W2 (F7) — idempotent-dispatch replay for `(child_sid, key)`.
    pub fn dispatch_idem_replay(&mut self, child_sid: &str, key: &str) -> Option<String> {
        self.dispatch_idem
            .get(&crate::delegation::IdemCache::scoped(child_sid, key))
    }

    /// v0.9.0 W2 (F7) — record a successful dispatch's response body under
    /// `(child_sid, key)` so a client retry replays it instead of double-dispatching.
    pub fn dispatch_idem_record(&mut self, child_sid: &str, key: &str, body: &str) {
        self.dispatch_idem.put(
            crate::delegation::IdemCache::scoped(child_sid, key),
            body.to_string(),
        );
    }

    /// v0.9.0 W2 (F2) — `(vendor, host, slug)` for a live sid (for the
    /// `delegation_*` event fields). `None` when the sid isn't tracked.
    pub fn session_vendor_host_slug(&self, sid: &str) -> Option<(AgentVendor, String, String)> {
        self.sessions
            .get(sid)
            .map(|s| (s.vendor, s.host.clone(), s.project.clone()))
    }

    /// v0.9.5 feedback fix — is `sid`'s vendor turn still in flight? Reads the
    /// same `turn_started_at` cell the submit path sets and the pump clears on
    /// every terminal boundary (protocol-independent). `false` for an unknown sid. A
    /// `wait_seconds` dispatch uses this to keep waiting past interim assistant
    /// messages (legacy harness narrates mid-turn) until the TASK actually finishes.
    pub fn session_turn_in_flight(&self, sid: &str) -> bool {
        self.sessions
            .get(sid)
            .map(|s| {
                s.turn_started_at
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// Seed a child's durable record directly, for a fixture standing in for a
    /// previous daemon life. Goes through the claim like every other write.
    #[cfg(test)]
    pub(crate) fn seed_delegation_store_for_test(
        project_dir: &Path,
        claim: &DelegationStoreClaim,
        store: &patele_harness::DelegationRequests,
    ) -> Result<()> {
        delegation_store_io::write_blocking(project_dir, claim, store)
    }

    /// Key of the per-child single-flight claim over a child's delegation
    /// requests. One key, so every writer queues behind the same door.
    fn delegation_claim_key(child_sid: &str) -> ChatKey {
        ChatKey::new("delegation-store", child_sid, child_sid)
    }

    /// Take the claim over `child_sid`'s requests, waiting as long as it takes.
    ///
    /// For writers with nobody to fail back to — the notifier and the startup
    /// reconcile. A caller answering a request within a queue budget uses
    /// [`Self::claim_delegation_store_within`].
    pub(crate) async fn claim_delegation_store(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        child_sid: &str,
    ) -> DelegationStoreClaim {
        let claims = Arc::clone(
            &crate::latency::gateway_lock(gateway, "delegation.claim")
                .await
                .spawn_claims,
        );
        DelegationStoreClaim {
            child_sid: child_sid.to_string(),
            _guard: claims
                .lock_for(&Self::delegation_claim_key(child_sid))
                .await,
        }
    }

    /// The deadline-bounded flavour, for a request path that owes its caller an
    /// answer inside the queue budget.
    pub(crate) async fn claim_delegation_store_within(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        child_sid: &str,
        deadline: GatewayDeadline,
    ) -> Result<DelegationStoreClaim> {
        let claims = Arc::clone(&deadline.lock(gateway).await?.spawn_claims);
        let guard = tokio::time::timeout_at(
            deadline.expires_at.into(),
            claims.lock_for(&Self::delegation_claim_key(child_sid)),
        )
        .await
        .map_err(|_| GatewayRequestError::QueueDeadline)?;
        Ok(DelegationStoreClaim {
            child_sid: child_sid.to_string(),
            _guard: guard,
        })
    }

    /// Accept one dispatch against `child_sid` and make it durable BEFORE the
    /// vendor is written to (issue #201).
    ///
    /// Returns the new `request_id`, or `None` when the child's project cannot
    /// be resolved (no project = no place to record it, and a dispatch nobody
    /// can ever resolve must fail loudly at the caller). `parent_sid` is the
    /// DISPATCHER's principal — usually, but not necessarily, the spawner.
    ///
    /// A request is APPENDED: it never touches an existing one's parent,
    /// notify mode, title or binding. That is the whole point — a second
    /// dispatch to a busy child used to overwrite the first one's watch, so
    /// the first task's completion arrived under the second task's name and
    /// went to whichever parent happened to dispatch last.
    ///
    /// TEST-ONLY, and gated so it stays that way: this is the one mutator that
    /// does not take a [`DelegationStoreClaim`], because a `&mut self` caller
    /// already holds the gateway lock and cannot await one. Production writes
    /// go through [`Self::accept_delegation_request_shared`], under the claim.
    #[cfg(test)]
    pub fn accept_delegation_request(
        &mut self,
        claim: &DelegationStoreClaim,
        parent_sid: &str,
        notify: patele_harness::NotifyMode,
        title: Option<String>,
        routing: TurnRouting,
        idempotency_key: Option<String>,
    ) -> Option<String> {
        // A request is a DISK fact: all it needs is the child's project, which
        // an idle-released session still carries in its `meta.json`. Resolving
        // live-only silently skipped every cold child (issue #7).
        let child_sid = claim.child_sid();
        let resolved = self.session_resolve_any(child_sid)?;
        let project_dir = resolved.project_dir;
        let slug = resolved.project;
        let mut store =
            patele_harness::read_delegation_requests(&project_dir, child_sid).unwrap_or_default();
        let request = patele_harness::DelegationRequest::accepted(
            parent_sid,
            notify,
            title,
            routing,
            idempotency_key,
        );
        let request_id = request.request_id.clone();
        store.accept(request);
        if let Err(e) = delegation_store_io::write_blocking(&project_dir, claim, &store) {
            tracing::warn!(child = %child_sid, err = %e, "patele-im: failed to write delegation.json");
            return None;
        }
        let generation = if self.delegations.contains_key(child_sid) {
            0
        } else {
            self.next_live_generation()
        };
        let entry = self
            .delegations
            .entry(child_sid.to_string())
            .or_insert_with(|| DelegationMirror {
                generation,
                slug,
                project_dir,
                store: patele_harness::DelegationRequests::default(),
                request_waits: HashMap::new(),
                read_waits: HashMap::new(),
                delivering_now: HashSet::new(),
                suppressed: HashSet::new(),
                provisional: HashMap::new(),
            });
        entry.store = store;
        self.delegation_watch_set
            .write()
            .unwrap()
            .insert(child_sid.to_string());
        Some(request_id)
    }

    /// Accept a request, submit its task, and bind the two — the exact
    /// sequence `dispatch_task` performs, without the lock-narrowed shared
    /// dance. Returns the `request_id` so a test can assert on the request the
    /// way the MCP surface does.
    #[cfg(test)]
    pub(crate) async fn dispatch_for_test(
        &mut self,
        child_sid: &str,
        parent_sid: &str,
        notify: patele_harness::NotifyMode,
        title: Option<String>,
        text: &str,
    ) -> String {
        let request_id = self
            .accept_delegation_request(
                &DelegationStoreClaim::for_test(child_sid),
                parent_sid,
                notify,
                title,
                TurnRouting::Queue,
                None,
            )
            .expect("the child accepts a request");
        let receipt = self
            .submit_to_sid(child_sid, text.to_string())
            .await
            .expect("the task is submitted");
        self.bind_delegation_request_for_test(
            &DelegationStoreClaim::for_test(child_sid),
            &request_id,
            &receipt,
        );
        request_id
    }

    /// The binding half of [`Self::dispatch_for_test`], for a test that drives
    /// the submit itself.
    #[cfg(test)]
    pub(crate) fn bind_delegation_request_for_test(
        &mut self,
        claim: &DelegationStoreClaim,
        request_id: &str,
        exec_turn_id: &str,
    ) {
        let child_sid = claim.child_sid();
        let Some(mirror) = self.delegations.get_mut(child_sid) else {
            return;
        };
        let project_dir = mirror.project_dir.clone();
        let Some(request) = mirror.store.get_mut(request_id) else {
            return;
        };
        request.turn_id = Some(exec_turn_id.to_string());
        request.state = patele_harness::RequestState::Submitted;
        let store = mirror.store.clone();
        let _ = delegation_store_io::write_blocking(&project_dir, claim, &store);
    }

    /// Declare that the caller is BLOCKING on `request_id`'s completion for
    /// `seconds`, so that answer is delivered to it inline instead of being
    /// pushed to it a second time as a notification turn.
    ///
    /// The decision belongs here, at accept time, not to a disarm after the
    /// fact: the notifier runs straight off the pump at the boundary while a
    /// waiter reaches the same boundary through an event broadcast plus two
    /// file reads, so a post-hoc disarm loses that race essentially always
    /// (measured 2026-09-04: `delegation_notified` 1 ms after
    /// `delegation_completed`, while the parent already held the answer — the
    /// parent then paid a whole extra turn to say it had already reported it).
    ///
    /// Per REQUEST, not per child: a parent blocked on B is not holding A, so
    /// A's completion is still pushed to it (issue #201).
    pub fn claim_request_wait(&mut self, child_sid: &str, request_id: &str, seconds: u64) -> bool {
        let Some(mirror) = self.delegations.get_mut(child_sid) else {
            return false;
        };
        mirror.request_waits.insert(
            request_id.to_string(),
            Instant::now() + Duration::from_secs(seconds),
        );
        mirror.suppressed.remove(request_id);
        true
    }

    /// Release [`Self::claim_request_wait`], answering whether that request's
    /// boundary was suppressed in the waiter's favour while it held the claim
    /// — i.e. whether the completion it was blocking for has already happened
    /// and is the waiter's to report. Both sides touch this under the gateway
    /// lock, so a waiter that times out in the same instant as the boundary
    /// either sees the suppressed mark here (and reports the answer) or
    /// releases first (and the notifier delivers). Exactly one of the two.
    pub fn release_request_wait(&mut self, child_sid: &str, request_id: &str) -> bool {
        let Some(mirror) = self.delegations.get_mut(child_sid) else {
            return false;
        };
        mirror.request_waits.remove(request_id);
        mirror.suppressed.remove(request_id)
    }

    /// The `agent_read{sid,wait}` twin of [`Self::claim_request_wait`]: a
    /// reader blocking on the child's next boundary holds whatever that
    /// boundary answered FOR IT, so its own requests are not also pushed.
    /// Another parent's requests on the same child are untouched — a third
    /// party reading someone else's child must never take that child's
    /// notification away from the session that hired it.
    pub fn claim_read_wait(&mut self, child_sid: &str, parent_sid: &str, seconds: u64) -> bool {
        let Some(mirror) = self.delegations.get_mut(child_sid) else {
            return false;
        };
        if !mirror
            .store
            .outstanding()
            .any(|request| request.parent_sid == parent_sid)
        {
            return false;
        }
        mirror.read_waits.insert(
            parent_sid.to_string(),
            Instant::now() + Duration::from_secs(seconds),
        );
        true
    }

    /// Release a read wait, answering whether any of that parent's requests was
    /// suppressed in its favour while it held the claim.
    pub fn release_read_wait(&mut self, child_sid: &str, parent_sid: &str) -> bool {
        let Some(mirror) = self.delegations.get_mut(child_sid) else {
            return false;
        };
        mirror.read_waits.remove(parent_sid);
        let mine: Vec<String> = mirror
            .store
            .requests
            .iter()
            .filter(|request| request.parent_sid == parent_sid)
            .map(|request| request.request_id.clone())
            .collect();
        let mut suppressed = false;
        for id in mine {
            suppressed |= mirror.suppressed.remove(&id);
        }
        suppressed
    }

    /// This parent's most recent outstanding request on this child — the
    /// precedent an omitted `notify` inherits, so a follow-up that names no
    /// mode is not silently downgraded to the default (issue #201: a parent's
    /// deliberate `final` became `brief` on the next message and it made a
    /// 15-minute decision off a 443-character excerpt).
    pub fn delegation_notify_precedent(
        &self,
        child_sid: &str,
        parent_sid: &str,
    ) -> Option<patele_harness::NotifyMode> {
        self.delegations
            .get(child_sid)?
            .store
            .latest_outstanding_for(parent_sid)
            .map(|request| request.notify)
    }

    /// Lock-narrowed durable request registration for MCP dispatch. JSON
    /// read/fsync/rename run on the blocking pool, and the live session
    /// generation is rechecked before the hot-path mirror becomes visible.
    ///
    /// The caller owns the [`DelegationStoreClaim`] and keeps it through the
    /// submit and the bind, so the request cannot be observed half-registered.
    #[allow(clippy::too_many_arguments)]
    pub async fn accept_delegation_request_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        claim: &DelegationStoreClaim,
        parent_sid: &str,
        notify: patele_harness::NotifyMode,
        title: Option<String>,
        routing: TurnRouting,
        idempotency_key: Option<String>,
        deadline: GatewayDeadline,
    ) -> Result<Option<String>> {
        let child_sid = claim.child_sid();
        let (project_dir, slug, session_generation) = {
            let guard = deadline.lock(&gateway).await?;
            // Live-or-disk, for the reason [`Self::accept_delegation_request`]
            // gives: the dispatch that follows resumes the child, so a live
            // thread is `submit`'s precondition, never the record's (issue #7).
            let Some(resolved) = guard.session_resolve_any(child_sid) else {
                return Ok(None);
            };
            // `None` = the child is cold right now. Not an error: the fence
            // below reads it as "there was no body to be replaced".
            let generation = guard
                .sessions
                .get(child_sid)
                .map(|session| session.generation);
            (resolved.project_dir, resolved.project, generation)
        };
        let io_dir = project_dir.clone();
        let io_child = child_sid.to_string();
        let request = patele_harness::DelegationRequest::accepted(
            parent_sid,
            notify,
            title,
            routing,
            idempotency_key,
        );
        let request_id = request.request_id.clone();
        // Read AND write inside the claim: an accept that snapshotted the file
        // before somebody else's write would put back a store in which that
        // write never happened (issue #201).
        let old_store = tokio::task::spawn_blocking(move || {
            patele_harness::read_delegation_requests(&io_dir, &io_child)
        })
        .await
        .map_err(|error| {
            GatewayRequestError::StorageReadCorrupt(format!(
                "delegation request task failed for {child_sid}: {error}"
            ))
        })?;
        let mut store = old_store.clone().unwrap_or_default();
        store.accept(request);
        delegation_store_io::write(&project_dir, claim, store.clone())
            .await
            .map_err(|error| {
                GatewayRequestError::StorageWriteFailed(format!(
                    "accepting a request on {child_sid}: {error:#}"
                ))
            })?;

        let mut guard = match deadline.lock(&gateway).await {
            Ok(guard) => guard,
            Err(error) => {
                Self::restore_delegation_store(&project_dir, claim, old_store).await;
                return Err(error);
            }
        };
        let committed = {
            let session_matches = match (guard.sessions.get(child_sid), session_generation) {
                // Live at both ends: it must still be the same body.
                (Some(session), Some(armed)) => {
                    session.generation == armed && session.project == slug
                }
                // Cold when the record was written, resumed while it was being
                // written: a sid is monotonic and never reused, so the project
                // settles identity by itself.
                (Some(session), None) => session.project == slug,
                // Still cold, or released mid-write: nothing can have taken its
                // place under the same sid.
                (None, _) => true,
            };
            if !session_matches {
                false
            } else {
                // The generation identifies this mirror ENTRY, and is minted
                // only when the entry is created. It used to be bumped on every
                // accept, which made it a "something changed" counter rather
                // than an identity — and the notifier's commit fence, which
                // compares it against the value the plan captured, then aborted
                // whenever a dispatch landed mid-delivery. That abort happened
                // AFTER the parent had already been notified, leaving the
                // request outstanding and the turn unrecorded, so a restart
                // reconcile delivered the same completion a second time. An
                // append cannot invalidate the completion of a request bound to
                // a turn that has already ended; only replacing the entry can,
                // and that still gets a fresh generation below.
                let generation = if guard.delegations.contains_key(child_sid) {
                    0
                } else {
                    guard.next_live_generation()
                };
                let entry = guard
                    .delegations
                    .entry(child_sid.to_string())
                    .or_insert_with(|| DelegationMirror {
                        generation,
                        slug: slug.clone(),
                        project_dir: project_dir.clone(),
                        store: patele_harness::DelegationRequests::default(),
                        request_waits: HashMap::new(),
                        read_waits: HashMap::new(),
                        delivering_now: HashSet::new(),
                        suppressed: HashSet::new(),
                        provisional: HashMap::new(),
                    });
                entry.store = store;
                guard
                    .delegation_watch_set
                    .write()
                    .unwrap()
                    .insert(child_sid.to_string());
                true
            }
        };
        drop(guard);
        if committed {
            return Ok(Some(request_id));
        }
        Self::restore_delegation_store(&project_dir, claim, old_store).await;
        Err(GatewayRequestError::SessionGenerationConflict(child_sid.to_string()).into())
    }

    /// Write the child's CURRENT mirror to disk, under a claim the caller
    /// holds. The snapshot is taken under the gateway lock and the IO runs off
    /// it — but inside the claim, which is what makes the file a projection of
    /// the mirror rather than a race between two of them.
    async fn persist_delegation_store(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        claim: &DelegationStoreClaim,
    ) -> Result<()> {
        let snapshot = crate::latency::gateway_lock(gateway, "delegation.persist")
            .await
            .delegations
            .get(claim.child_sid())
            .map(|mirror| (mirror.project_dir.clone(), mirror.store.clone()));
        let Some((project_dir, store)) = snapshot else {
            return Ok(());
        };
        if let Err(error) = delegation_store_io::write(&project_dir, claim, store).await {
            tracing::warn!(
                child = %claim.child_sid(),
                %error,
                "patele-im: failed to persist delegation.json"
            );
            return Err(error);
        }
        Ok(())
    }

    /// Release a delivery claim that could not be made durable, in memory and
    /// (best effort) on disk. The completion stays owed.
    async fn abandon_delivery(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        claim: &DelegationStoreClaim,
        dedup_key: &str,
    ) {
        {
            let mut guard = crate::latency::gateway_lock(gateway, "notifier.abandon").await;
            if let Some(mirror) = guard.delegations.get_mut(claim.child_sid()) {
                mirror.store.abandon_delivery(dedup_key);
                mirror.delivering_now.remove(dedup_key);
            }
        }
        let _ = Self::persist_delegation_store(gateway, claim).await;
    }

    /// Put back what was on disk before a write that could not be committed.
    async fn restore_delegation_store(
        project_dir: &Path,
        claim: &DelegationStoreClaim,
        old: Option<patele_harness::DelegationRequests>,
    ) {
        match old {
            Some(old) => {
                let _ = delegation_store_io::write(project_dir, claim, old).await;
            }
            None => delegation_store_io::remove(project_dir, claim).await,
        }
    }

    /// Bind an accepted request to what the adapter actually did with it: the
    /// EXECUTION turn it will run in, the disposition, and its queue position.
    ///
    /// The binding is the identity a completion is matched on. It is recorded
    /// the moment the adapter answers, before the caller is told anything, so
    /// a boundary that arrives immediately afterwards already knows whose
    /// answer it is — and DURABLY, before the caller releases the adapter's
    /// completion fence, because a turn that ends with its request unbound on
    /// disk can never be rebound by any later life.
    ///
    /// A failure is returned, never swallowed: the mirror keeps the binding
    /// (best effort for this process) and the request is marked so every live
    /// surface reports it `unknown` rather than promising a correlation that a
    /// restart would not honour.
    pub async fn bind_delegation_request_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        claim: &DelegationStoreClaim,
        request_id: &str,
        receipt: &TurnReceipt,
    ) -> Result<()> {
        let child_sid = claim.child_sid();
        {
            let mut guard = crate::latency::gateway_lock(&gateway, "delegation.bind").await;
            // A row that is not there cannot be bound, and pretending
            // otherwise hands the caller a dispatch whose completion nothing
            // will ever match. Name what is missing.
            let Some(mirror) = guard.delegations.get_mut(child_sid) else {
                return Err(GatewayRequestError::StorageWriteFailed(format!(
                    "no delegation record for {child_sid}; request {request_id} cannot be bound"
                ))
                .into());
            };
            let Some(request) = mirror.store.get_mut(request_id) else {
                return Err(GatewayRequestError::StorageWriteFailed(format!(
                    "request {request_id} is no longer recorded on {child_sid}; it cannot be bound"
                ))
                .into());
            };
            request.turn_id = Some(receipt.turn_id.clone());
            request.queue_position = receipt.queue_position;
            request.state = match receipt.disposition {
                Some(TurnDisposition::Queued) => patele_harness::RequestState::Queued,
                // `Injected` joined a turn the harness is ALREADY observed
                // running — the fact `Executing` records. Waiting for a
                // `TurnOpened` that already happened left every mid-turn
                // steer reading `submitted` until it was answered (excore
                // s1190's status ping, 2026-09-20).
                Some(TurnDisposition::Injected) => patele_harness::RequestState::Executing,
                // `Started` means the bytes reached the harness. That is NOT
                // proof the model read them, so the state stops at
                // `Submitted` until a turn is observed opening (issue #201).
                Some(TurnDisposition::Started) | None => patele_harness::RequestState::Submitted,
            };
        }
        let failure = match Self::persist_delegation_store(&gateway, claim).await {
            Ok(()) => return Ok(()),
            Err(error) => format!("{error:#}"),
        };
        tracing::warn!(
            child = %child_sid,
            request = %request_id,
            error = %failure,
            "patele-im: a delegation binding could not be made durable; this request \
             cannot be rebound after a restart and now reads `unknown`"
        );
        if let Some(request) = crate::latency::gateway_lock(&gateway, "delegation.bind.failed")
            .await
            .delegations
            .get_mut(child_sid)
            .and_then(|mirror| mirror.store.get_mut(request_id))
        {
            request.bind_error = Some(failure.clone());
        }
        Err(GatewayRequestError::StorageWriteFailed(failure).into())
    }

    /// The vendor opened `to` by itself to carry on the work of `from`, so
    /// every outstanding request bound to `from` moves onto `to`.
    ///
    /// This is what makes a dispatched task survive a vendor that wakes its own
    /// model: pi answers a `<task-notification>` in a brand-new turn every
    /// time a background task, a `Monitor` or an `Agent` it launched finishes,
    /// and the receipt is on the LAST of those turns. Binding by identity, so a
    /// continuation adopts only what it is actually continuing — a request
    /// bound to some other turn (a line still parked, another dispatch already
    /// running) is untouched (GitHub #198/#199).
    fn rebind_delegation_continuation(
        &mut self,
        claim: &DelegationStoreClaim,
        from: &str,
        to: &str,
    ) -> bool {
        let Some(mirror) = self.delegations.get_mut(claim.child_sid()) else {
            return false;
        };
        let moved = mirror.store.rebind_continuation(from, to);
        if moved > 0 {
            tracing::debug!(
                child = %claim.child_sid(),
                %from,
                %to,
                moved,
                "patele-im: requests followed their work onto a vendor continuation turn"
            );
        }
        moved > 0
    }

    /// A boundary that settled nothing: record it against every request bound
    /// to it and leave the bindings alone. The trail is what a reader sees
    /// instead of silence while the vendor keeps working (GitHub #198).
    fn note_delegation_progress(
        &mut self,
        claim: &DelegationStoreClaim,
        exec_turn_id: &str,
    ) -> bool {
        let Some(mirror) = self.delegations.get_mut(claim.child_sid()) else {
            return false;
        };
        mirror.store.note_progress(exec_turn_id) > 0
    }

    /// A turn opened on `child_sid`: every request bound to it is now OBSERVED
    /// executing — the fourth of the four delivery facts, and the one a stdin
    /// flush never proves.
    fn mark_delegation_requests_executing(
        &mut self,
        claim: &DelegationStoreClaim,
        exec_turn_id: &str,
    ) -> bool {
        let Some(mirror) = self.delegations.get_mut(claim.child_sid()) else {
            return false;
        };
        let mut changed = false;
        for request in mirror.store.requests.iter_mut() {
            if request.turn_id.as_deref() == Some(exec_turn_id)
                && matches!(
                    request.state,
                    patele_harness::RequestState::Queued
                        | patele_harness::RequestState::Submitted
                        | patele_harness::RequestState::Accepted
                )
            {
                request.state = patele_harness::RequestState::Executing;
                request.queue_position = None;
                changed = true;
            }
        }
        // The caller persists it OFF the gateway lock; nothing here touches the
        // filesystem while the hot path is blocked on us.
        changed
    }

    /// Drop ONE request (its dispatch never went out, or it was withdrawn).
    /// The child's other requests are untouched.
    pub async fn drop_delegation_request_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        claim: &DelegationStoreClaim,
        request_id: &str,
    ) {
        let child_sid = claim.child_sid();
        let emptied = {
            let mut guard = gateway.lock().await;
            let (empty, project_dir) = {
                let Some(mirror) = guard.delegations.get_mut(child_sid) else {
                    return;
                };
                mirror
                    .store
                    .requests
                    .retain(|request| request.request_id != request_id);
                mirror.request_waits.remove(request_id);
                mirror.suppressed.remove(request_id);
                (mirror.store.is_empty(), mirror.project_dir.clone())
            };
            empty.then(|| {
                guard.delegations.remove(child_sid);
                guard
                    .delegation_watch_set
                    .write()
                    .unwrap()
                    .remove(child_sid);
                project_dir
            })
        };
        // Nothing left to mirror = nothing left on disk. Otherwise the one
        // persist path writes what the mirror now says.
        match emptied {
            Some(project_dir) => delegation_store_io::remove(&project_dir, claim).await,
            None => {
                let _ = Self::persist_delegation_store(&gateway, claim).await;
            }
        }
    }

    /// v0.9.0 W4 (F4) — child sids with at least one OUTSTANDING request, for
    /// the team view graph's best-effort `edges[].active` seed. Honest scope:
    /// the entry disappears the moment the last dispatched task completes, so
    /// this is a snapshot of work IN FLIGHT — the client corrects it live from
    /// `dispatched`/`completed` SSE frames.
    pub fn armed_delegation_watch_sids(&self) -> std::collections::HashSet<String> {
        self.delegations
            .iter()
            .filter(|(_, mirror)| mirror.outstanding_count() > 0)
            .map(|(child, _)| child.clone())
            .collect()
    }

    /// Number of children currently holding at least one outstanding request.
    pub fn armed_delegation_watch_count(&self) -> u32 {
        self.delegations
            .values()
            .filter(|mirror| mirror.outstanding_count() > 0)
            .count()
            .try_into()
            .unwrap_or(u32::MAX)
    }

    /// The bounded request rows `agent_read{sid}` shows: outstanding first (in
    /// acceptance order), then the most recent resolved ones. Each row says
    /// what patele actually knows and marks the rest `unknown`.
    pub fn delegation_request_rows(&self, child_sid: &str, limit: usize) -> Vec<serde_json::Value> {
        self.delegation_request_page(child_sid, limit, true).0
    }

    /// GitHub #205: completed request history is opt-in. Count before limiting
    /// so a budgeted read can report omitted rows without serializing them all.
    pub fn delegation_request_page(
        &self,
        child_sid: &str,
        limit: usize,
        include_history: bool,
    ) -> (Vec<serde_json::Value>, usize) {
        let Some(mirror) = self.delegations.get(child_sid) else {
            return (Vec::new(), 0);
        };
        let held = self.retained_lines(&mirror.project_dir, child_sid);
        let mut ordered: Vec<&patele_harness::DelegationRequest> =
            mirror.store.outstanding().collect();
        ordered.extend(
            mirror
                .store
                .requests
                .iter()
                .filter(|request| include_history && request.state.is_terminal())
                .rev(),
        );
        let total = ordered.len();
        let rows = ordered
            .into_iter()
            .take(limit)
            .map(|request| delegation_request_row(request, &held))
            .collect();
        (rows, total)
    }

    /// `parent_sid`'s outstanding request ids on `child_sid`, in acceptance
    /// order — what a reader was waiting on, and what it can report resolved
    /// once they are gone.
    pub fn outstanding_request_ids(&self, child_sid: &str, parent_sid: &str) -> Vec<String> {
        let Some(mirror) = self.delegations.get(child_sid) else {
            return Vec::new();
        };
        mirror
            .store
            .outstanding()
            .filter(|request| request.parent_sid == parent_sid)
            .map(|request| request.request_id.clone())
            .collect()
    }

    /// Does `parent_sid` hold any outstanding request on `child_sid`?
    /// Disarming needs the request's OWN parent, never the reader's word for
    /// it.
    pub fn parent_holds_delegation_request(&self, child_sid: &str, parent_sid: &str) -> bool {
        self.delegations.get(child_sid).is_some_and(|mirror| {
            mirror
                .store
                .outstanding()
                .any(|request| request.parent_sid == parent_sid)
        })
    }

    /// The generation stamped on a child's mirror ENTRY — its identity, which
    /// an append must never change (see the notifier's commit fence).
    #[cfg(test)]
    pub(crate) fn delegation_mirror_generation(&self, child_sid: &str) -> Option<u64> {
        self.delegations
            .get(child_sid)
            .map(|mirror| mirror.generation)
    }

    /// One outstanding request's state, for a dispatcher polling its own.
    pub fn delegation_request_state(
        &self,
        child_sid: &str,
        request_id: &str,
    ) -> Option<patele_harness::RequestState> {
        self.delegations
            .get(child_sid)?
            .store
            .get(request_id)
            .map(|request| request.state)
    }

    /// The `turns.jsonl` row that answered `request_id`, once it has one.
    pub fn delegation_request_answer(&self, child_sid: &str, request_id: &str) -> Option<String> {
        self.delegations
            .get(child_sid)?
            .store
            .get(request_id)?
            .answered_turn
            .clone()
    }

    fn plan_delegation_delivery(
        &mut self,
        claim: &DelegationStoreClaim,
        signal: crate::delegation::DelegationSignal,
    ) -> Option<DelegationDeliveryPlan> {
        use patele_harness::NotifyMode;
        debug_assert_eq!(claim.child_sid(), signal.child_sid);
        if !signal.boundary {
            return None;
        }
        let dedup_key = crate::delegation::final_dedup_key(&signal.turn_id);
        let emitter = self.delegation_progress_emitter();
        let mirror = self.delegations.get_mut(&signal.child_sid)?;
        if mirror.store.notified_turns.iter().any(|t| t == &dedup_key) {
            return None;
        }
        let generation = mirror.generation;
        let slug = mirror.slug.clone();
        // Requests BOUND to the turn that just ended — the only ones this
        // boundary can honestly resolve. Completion is matched by IDENTITY and
        // nothing else: not by FIFO position, not by timestamp, not by
        // "whatever is submitted" (issue #201).
        let resolved: Vec<patele_harness::DelegationRequest> = signal
            .exec_turn_id
            .as_deref()
            .map(|exec| mirror.store.bound_to(exec).cloned().collect())
            .unwrap_or_default();
        if resolved.is_empty() {
            // A boundary nobody's request is bound to answers NOBODY. It is a
            // turn somebody else started — the child's own human typed to it,
            // a recovered turn ended, an injected message completed — or it
            // came off a channel whose event ids the submit path never sees
            // (the frozen `terminal` protocol mints `turn-<nanos>` at
            // send-keys time while its events carry hook-minted ids). Falling
            // back to "resolve everything submitted" answered queued work off
            // an unrelated turn and is exactly the mis-attribution this design
            // removes; the honest state is that those requests stay where they
            // are, with delivery `unknown` until a turn they ARE bound to ends.
            let outstanding = mirror.store.outstanding().count();
            if outstanding > 0 {
                tracing::warn!(
                    child = %signal.child_sid,
                    exec_turn = ?signal.exec_turn_id,
                    outstanding,
                    "patele-im: turn boundary carries no request binding; \
                     it resolves nothing and the outstanding requests keep waiting"
                );
            }
            return None;
        }
        // What is left waiting on this child AFTER this boundary — the number
        // a parent needs to decide whether to wait or chase.
        let remaining_queued = mirror
            .store
            .outstanding()
            .filter(|request| !resolved.iter().any(|r| r.request_id == request.request_id))
            .count();
        // PHASE (a) of the two-phase notification protocol: CLAIM the boundary,
        // durably, before anyone is woken — and resolve nothing yet.
        //
        // Marking the requests answered here instead would have suppressed a
        // completion that a crash stopped from ever being delivered; recording
        // the claim only at commit let two deliveries of one boundary both wake
        // the parent. The marker is the middle ground: it blocks a second
        // delivery in THIS life (`delivering_now`), it survives on disk so a
        // restart knows the notification is still owed, and it says nothing
        // about the requests, which stay outstanding until the parent has
        // actually been told. At-least-once across a crash, at-most-once
        // within a life.
        if mirror.delivering_now.contains(&dedup_key) {
            return None;
        }
        let attempt = mirror.store.begin_delivery(
            &dedup_key,
            signal.exec_turn_id.clone(),
            resolved
                .iter()
                .map(|request| request.request_id.clone())
                .collect(),
        )?;
        mirror.delivering_now.insert(dedup_key.clone());
        if attempt > 1 {
            tracing::warn!(
                child = %signal.child_sid,
                turn = %dedup_key,
                attempt,
                "patele-im: redelivering a completion a previous life never finished"
            );
        }
        // Per request: is it carried by a notification at all?
        let mut deliveries = Vec::new();
        for request in resolved {
            let claimed_inline = mirror.wait_claimed(&request);
            if claimed_inline {
                mirror.suppressed.insert(request.request_id.clone());
            }
            let notified = request.notify != NotifyMode::Off && !claimed_inline;
            deliveries.push(DelegationDelivery { request, notified });
        }
        // Per parent: ONE notification naming every carried request, in
        // dispatch order. The excerpt cap is the widest any of them asked for
        // (`final` over `brief`): the parent reads the answer once.
        let mut parents: Vec<&str> = Vec::new();
        for delivery in deliveries.iter().filter(|d| d.notified) {
            if !parents.contains(&delivery.request.parent_sid.as_str()) {
                parents.push(&delivery.request.parent_sid);
            }
        }
        let notifications = parents
            .into_iter()
            .map(|parent| {
                let carried: Vec<&patele_harness::DelegationRequest> = deliveries
                    .iter()
                    .filter(|d| d.notified && d.request.parent_sid == parent)
                    .map(|d| &d.request)
                    .collect();
                let answered: Vec<crate::delegation::AnsweredRequest<'_>> = carried
                    .iter()
                    .map(|request| crate::delegation::AnsweredRequest {
                        id: &request.request_id,
                        title: request.title.as_deref(),
                    })
                    .collect();
                let excerpt_cap = carried
                    .iter()
                    .map(|request| crate::delegation::notification_answer_max_chars(request.notify))
                    .max()
                    .unwrap_or(crate::delegation::NOTIFICATION_ANSWER_MAX_CHARS);
                let text = crate::delegation::build_notification_text_with_outcome(
                    &crate::delegation::DelegationSummary {
                        sid: &signal.child_sid,
                        vendor: vendor_str(signal.vendor),
                        turn_id: &signal.turn_id,
                        outcome: if signal.vendor_error {
                            crate::delegation::DelegationOutcome::Failed {
                                kind: signal.error_kind.clone(),
                                error: None,
                            }
                        } else {
                            crate::delegation::DelegationOutcome::Done
                        },
                        context_pct: signal.context_pct,
                        turn: signal.turn,
                        cost_usd: None,
                        answer: &signal.tail,
                        conclusion: signal.conclusion.as_deref(),
                        requests: &answered,
                        remaining_queued,
                    },
                    excerpt_cap,
                );
                ParentNotification {
                    parent_sid: parent.to_string(),
                    request_ids: carried.iter().map(|r| r.request_id.clone()).collect(),
                    text,
                }
            })
            .collect();
        Some(DelegationDeliveryPlan {
            signal,
            generation,
            dedup_key,
            slug,
            deliveries,
            notifications,
            emitter,
        })
    }

    /// The replay grace ran out: no continuation turn claimed the work bound
    /// to `exec_turn_id`, so the boundary the injected line joined IS the
    /// answer — for the injected request and for every other request on that
    /// turn. Delivered through the ordinary terminal path, so the dedup set,
    /// the ledger rows and the notification text are exactly what a settled
    /// boundary would have produced. A no-op when a continuation turn already
    /// took the hold away.
    fn settle_provisional_boundary(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        child_sid: String,
        exec_turn_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        // A boxed `dyn Future`, not an `async fn`: deliver → (hold) →
        // spawn(settle) → deliver is a recursive async cycle, and the opaque
        // future types need one concrete edge to be computable at all.
        Box::pin(async move {
            let held = crate::latency::gateway_lock(&gateway, "notifier.replay_grace")
                .await
                .delegations
                .get_mut(&child_sid)
                .and_then(|mirror| mirror.provisional.remove(&exec_turn_id));
            let Some(mut signal) = held else {
                return;
            };
            tracing::info!(
                child = %child_sid,
                exec_turn = %exec_turn_id,
                "patele-im: no continuation turn followed the injected line within the replay \
                 grace; the boundary it joined is the answer"
            );
            signal.continuation = patele_harness::TurnContinuation::Settled;
            Self::deliver_delegation_signal_shared(gateway, signal).await;
        })
    }

    /// A released child's process is gone, and with it every hold its last
    /// boundary declared: the background task that would have woken it died,
    /// the injected line nobody replayed will never be replayed. Every request
    /// still bound to a turn that has a row on disk is answered by that row
    /// now — the rule the startup reconcile applies, for the same reason. A
    /// request whose line is still parked (no row) stays where it is; a
    /// release settles nothing that has not run (GitHub #197 E).
    ///
    /// Without this, excore s1190's parent (2026-09-20) waited from the
    /// held-open boundary at 19:39 through the idle release at 20:39 until a
    /// human typed to it at 02:16.
    fn settle_stranded_delegations_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        child_sid: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        // A boxed `dyn Future`, not an `async fn`: release → settle → deliver →
        // notify parent → resume parent → capacity release is a recursive async
        // cycle (bounded by the session count, lock-narrowed throughout), and
        // the opaque future types need one concrete edge to be computable.
        Box::pin(async move {
            let gateway = &gateway;
            let child_sid = child_sid.as_str();
            let project_dir = {
                let mut guard = crate::latency::gateway_lock(gateway, "release.stranded").await;
                let Some(mirror) = guard.delegations.get_mut(child_sid) else {
                    return;
                };
                mirror.provisional.clear();
                if mirror.store.outstanding().count() == 0 {
                    return;
                }
                mirror.project_dir.clone()
            };
            // IO off the lock. The pump that appended these rows was aborted when
            // the session was fenced out, so the file is quiescent.
            let all_turns =
                patele_harness::execution::turns_mirror::read_all_turns(&project_dir, child_sid)
                    .unwrap_or_default();
            let (vendor, host) =
                patele_harness::execution::session_meta::read_session_meta(&project_dir, child_sid)
                    .map(|m| (m.vendor, m.host))
                    .unwrap_or((AgentVendor::Pi, "local".to_string()));
            let claim = Self::claim_delegation_store(gateway, child_sid).await;
            let signals = {
                let mut guard = crate::latency::gateway_lock(gateway, "release.stranded").await;
                let Some(mirror) = guard.delegations.get_mut(child_sid) else {
                    return;
                };
                // The live store, not a copy: the plan below resolves off it.
                repair_continuation_bindings(&mut mirror.store, &all_turns);
                stranded_boundary_signals(child_sid, &mirror.store, &all_turns, vendor, &host)
            };
            drop(claim);
            for signal in signals {
                tracing::info!(
                    child = %child_sid,
                    exec_turn = ?signal.exec_turn_id,
                    "patele-im: released child left a held-open boundary; nothing can wake it now, \
                     so that boundary is delivered as the answer"
                );
                Self::deliver_delegation_signal_shared(Arc::clone(gateway), signal).await;
            }
        })
    }

    /// v0.9.0 W2 (F2/F7) — deliver one completed child turn to the parents of
    /// the requests BOUND to it, holding the gateway lock only to plan and to
    /// commit. It (a) emits `delegation_completed`, (b) — unless `notify:off`
    /// or an inline waiter — submits each request's own English notification to
    /// its own parent through the ordinary submit path (live=steer /
    /// dead=pending-turns FIFO), emitting `delegation_notified`, (c) records
    /// the turn in `notified_turns` so it is delivered AT-MOST-once, and (d)
    /// resolves exactly those requests — a request bound to a LATER turn stays
    /// outstanding, which is what stops one task's answer being reported as
    /// another's. A parent that no longer exists drops its own request (+ a
    /// warn); a store replaced mid-delivery (generation changed) is left alone.
    async fn deliver_delegation_signal_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        signal: crate::delegation::DelegationSignal,
    ) {
        // A boundary the vendor will wake itself out of resolves nobody: it is
        // recorded against the requests bound to it — which keep their binding,
        // and follow the work onto the continuation turn — and no parent hears
        // anything. Before the plan, because planning CLAIMS the boundary for
        // delivery, and a claim on a boundary nobody is being told about would
        // make a restart owe a notification for a turn that answered nothing
        // (GitHub #198/#199).
        if !signal.terminal() {
            let claim = Self::claim_delegation_store(&gateway, &signal.child_sid).await;
            let Some(exec_turn_id) = signal.exec_turn_id.clone() else {
                return;
            };
            let (noted, held, grace) = {
                let mut guard = crate::latency::gateway_lock(&gateway, "notifier.progress").await;
                let noted = guard.note_delegation_progress(&claim, &exec_turn_id);
                // A `Replay` hold is provisional: the boundary is kept so the
                // grace timer can deliver it if no continuation turn claims
                // the work. Only when something is bound to it — a boundary
                // nobody is waiting on has nothing to settle.
                let held = noted
                    && signal.continuation == patele_harness::TurnContinuation::Replay
                    && guard
                        .delegations
                        .get_mut(&signal.child_sid)
                        .map(|mirror| {
                            mirror
                                .provisional
                                .insert(exec_turn_id.clone(), signal.clone());
                        })
                        .is_some();
                (noted, held, guard.replay_grace)
            };
            // The one line that says WHY a parent has not been woken. The
            // silence here is how excore s1190 (2026-09-20) sat unexplained for
            // seven hours with both of its requests still `executing`.
            tracing::info!(
                child = %signal.child_sid,
                exec_turn = %exec_turn_id,
                continuation = ?signal.continuation,
                bound = noted,
                held,
                "patele-im: turn boundary is held open by the vendor; it resolves nothing yet"
            );
            if noted {
                // Best effort: the trail is a reader's fact, and every later
                // write of this store carries it. What must NOT happen — a
                // request resolved by this boundary — has already not happened.
                let _ = Self::persist_delegation_store(&gateway, &claim).await;
            }
            if held {
                let gateway = Arc::clone(&gateway);
                let child_sid = signal.child_sid.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(grace).await;
                    Self::settle_provisional_boundary(gateway, child_sid, exec_turn_id).await;
                });
            }
            return;
        }
        // Planning reads the bindings, so it queues behind whatever dispatch
        // is still making them: a child that answers in the microsecond after
        // its line was written must not be planned against a request the
        // dispatcher has accepted but not yet bound (issue #201).
        let plan = {
            let claim = Self::claim_delegation_store(&gateway, &signal.child_sid).await;
            let plan = crate::latency::gateway_lock(&gateway, "notifier.plan")
                .await
                .plan_delegation_delivery(&claim, signal);
            // The claim has to reach the DISK before this lock is released: the
            // accept path read-modify-writes the same file, and a marker that
            // lived only in memory was written straight back out of existence.
            match plan.as_ref() {
                None => None,
                Some(plan) => match Self::persist_delegation_store(&gateway, &claim).await {
                    Ok(()) => plan.dedup_key.clone().into(),
                    // Nobody is notified on an unpersisted claim. The requests
                    // stay outstanding and the marker is dropped, so the next
                    // reconcile finds the completion still owed and retries it
                    // — the alternative is a wake-up nothing on disk remembers.
                    Err(error) => {
                        tracing::warn!(
                            child = %plan.signal.child_sid,
                            exec_turn = ?plan.signal.exec_turn_id,
                            %error,
                            "patele-im: a delivery claim could not be persisted; \
                             not notifying, leaving the completion owed"
                        );
                        Self::abandon_delivery(&gateway, &claim, &plan.dedup_key).await;
                        None
                    }
                },
            }
            .map(|_| plan.expect("a claimed plan"))
        };
        let Some(plan) = plan else {
            return;
        };
        let child = plan.signal.child_sid.clone();
        // Reliability contract: durable append completes before any parent
        // notification turn is submitted. One `completed` row per resolved
        // request — the ledger edge belongs to the request, not to the turn.
        for delivery in &plan.deliveries {
            plan.emitter
                .emit(DelegationProgressRecord {
                    slug: plan.slug.clone(),
                    event: patele_harness::execution::progress_bridge::DELEGATION_COMPLETED
                        .to_string(),
                    parent_sid: delivery.request.parent_sid.clone(),
                    child_sid: child.clone(),
                    vendor: plan.signal.vendor,
                    host: plan.signal.host.clone(),
                    turn: Some(plan.signal.turn_id.clone()),
                    title: delivery.request.title.clone(),
                    reason: None,
                })
                .await;
        }
        let mut failed: Vec<String> = Vec::new();
        for notification in &plan.notifications {
            match Self::submit_to_sid_shared(
                Arc::clone(&gateway),
                &notification.parent_sid,
                notification.text.clone(),
                GatewayDeadline::start(),
            )
            .await
            {
                Ok(_) => {
                    // The ledger edge belongs to the request: one `notified`
                    // row per request the turn carried.
                    for delivery in plan
                        .deliveries
                        .iter()
                        .filter(|d| notification.request_ids.contains(&d.request.request_id))
                    {
                        plan.emitter
                            .emit(DelegationProgressRecord {
                                slug: plan.slug.clone(),
                                event:
                                    patele_harness::execution::progress_bridge::DELEGATION_NOTIFIED
                                        .to_string(),
                                parent_sid: delivery.request.parent_sid.clone(),
                                child_sid: child.clone(),
                                vendor: plan.signal.vendor,
                                host: plan.signal.host.clone(),
                                turn: Some(plan.signal.turn_id.clone()),
                                title: delivery.request.title.clone(),
                                reason: None,
                            })
                            .await;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        parent = %notification.parent_sid, %child, %error,
                        requests = ?notification.request_ids,
                        "patele-im: delegation notify failed; dropping those requests"
                    );
                    failed.extend(notification.request_ids.iter().cloned());
                }
            }
        }

        // Re-claimed for the commit: the parent notifications above ran off
        // both locks, and what is committed is the CURRENT mirror, not the
        // snapshot the plan took. The resolution itself already happened, at
        // plan time; this records who was actually told and persists the lot.
        let claim = Self::claim_delegation_store(&gateway, &child).await;
        let store = {
            let mut guard = crate::latency::gateway_lock(&gateway, "notifier.commit").await;
            let Some(current) = guard.delegations.get_mut(&child) else {
                return;
            };
            if current.generation != plan.generation {
                // Only a REPLACED entry lands here now — an append keeps the
                // generation, precisely so a dispatch arriving mid-delivery
                // cannot abort a commit whose notification has already gone out
                // and leave the request outstanding for a restart to redeliver.
                tracing::warn!(%child, "delegation store was replaced during unlocked delivery");
                return;
            }
            // PHASE (c): the parent has been told. Only NOW is the boundary
            // spent — it leaves `delivering` and joins the dedup set in one
            // step, and the requests it answered become terminal.
            current.delivering_now.remove(&plan.dedup_key);
            current.store.finish_delivery(&plan.dedup_key);
            for turn in &plan.signal.covered_turns {
                current.store.record_notified(turn);
            }
            let terminal = if plan.signal.vendor_error {
                patele_harness::RequestState::Failed
            } else {
                patele_harness::RequestState::Answered
            };
            for delivery in &plan.deliveries {
                let id = &delivery.request.request_id;
                if failed.iter().any(|f| f == id) {
                    // The parent is unreachable; the request cannot be
                    // delivered to anyone, so it leaves rather than lingering
                    // as an answer nobody will collect.
                    current.store.requests.retain(|r| &r.request_id != id);
                    continue;
                }
                if let Some(request) = current.store.get_mut(id) {
                    request.state = terminal;
                    request.queue_position = None;
                    request.answered_turn = Some(plan.signal.turn_id.clone());
                    request.notified = delivery.notified;
                }
            }
            if current.store.outstanding().count() == 0 {
                // No work is in flight for this child any more: the graph edge
                // goes quiet and the pump's hot-path filter stops paying for
                // it. The resolved rows stay on disk so a late reader still
                // sees what happened.
                guard.delegation_watch_set.write().unwrap().remove(&child);
            }
            guard
                .delegations
                .get(&child)
                .map(|mirror| mirror.store.clone())
        };
        if store.is_some() {
            if let Err(error) = Self::persist_delegation_store(&gateway, &claim).await {
                // The parent HAS been told; only the record of it failed. The
                // claim stays on disk, so the next reconcile redelivers — a
                // duplicate, which the contract allows, rather than a silent
                // divergence between what the parent knows and what the store
                // does.
                tracing::warn!(
                    %child,
                    %error,
                    "patele-im: a delivered completion could not be recorded; it \
                     stays claimed and will be redelivered"
                );
            }
        }
    }

    /// v0.9.0 W2 (F2) — the delegation notifier task: run once on the passed
    /// gateway handle. Startup reconcile delivers notifications missed while the
    /// daemon was down, then it drains the pump signal channel for the daemon's
    /// lifetime, delivering each completed watched child turn off the pump.
    pub async fn run_delegation_notifier(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<crate::delegation::DelegationPulse>,
    ) {
        Self::reconcile_delegations(Arc::clone(&gateway)).await;
        let watch_set = Arc::clone(
            &crate::latency::gateway_lock(&gateway, "notifier.watch_set")
                .await
                .delegation_watch_set,
        );
        while let Some(pulse) = rx.recv().await {
            let child = match &pulse {
                crate::delegation::DelegationPulse::TurnOpened { child_sid, .. } => {
                    child_sid.clone()
                }
                crate::delegation::DelegationPulse::Signal(signal) => signal.child_sid.clone(),
            };
            // The only notifier: a panic on one pulse must not end parent
            // notification for every delegation (issue #210 failure class).
            crate::supervise::contain_panic(
                "delegation notifier",
                &format!("child={child}"),
                Self::handle_delegation_pulse(&gateway, &watch_set, pulse),
            )
            .await;
        }
    }

    /// One pulse of [`Self::run_delegation_notifier`].
    async fn handle_delegation_pulse(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        watch_set: &std::sync::RwLock<HashSet<String>>,
        pulse: crate::delegation::DelegationPulse,
    ) {
        match pulse {
            crate::delegation::DelegationPulse::TurnOpened {
                child_sid,
                exec_turn_id,
                continues_from,
            } => {
                if !watch_set
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .contains(&child_sid)
                {
                    return;
                }
                // A store mutation: claimed like every other one, so it
                // cannot interleave with a dispatch's accept/bind pair.
                let claim = Self::claim_delegation_store(gateway, &child_sid).await;
                let (moved, changed) = {
                    let mut guard =
                        crate::latency::gateway_lock(gateway, "notifier.executing").await;
                    // Move the bindings FIRST, so the executing mark that
                    // follows finds the requests already on this turn. Both
                    // under one lock hold: a reader must never catch a
                    // request bound to a turn that has ended while the one
                    // continuing it is already running.
                    let moved = match continues_from.as_deref() {
                        Some(from) => {
                            // The vendor DID come back for the work: the
                            // boundary held under `from` was a checkpoint
                            // after all, not the answer.
                            if let Some(mirror) = guard.delegations.get_mut(&child_sid) {
                                mirror.provisional.remove(from);
                            }
                            guard.rebind_delegation_continuation(&claim, from, &exec_turn_id)
                        }
                        None => false,
                    };
                    (
                        moved,
                        moved | guard.mark_delegation_requests_executing(&claim, &exec_turn_id),
                    )
                };
                if changed {
                    // The executing flag alone is a display fact the next
                    // write carries anyway; a REBINDING is not. A move that
                    // never reaches disk leaves the request pointing at a
                    // turn that has already ended, and a restart would then
                    // read that turn's row as this request's answer.
                    if let Err(error) = Self::persist_delegation_store(gateway, &claim).await {
                        if moved {
                            tracing::warn!(
                                child = %child_sid,
                                turn = %exec_turn_id,
                                %error,
                                "patele-im: a continuation rebinding could not be made \
                                 durable; a restart may resolve it off the turn it left"
                            );
                        }
                    }
                }
            }
            crate::delegation::DelegationPulse::Signal(signal) => {
                let watched = watch_set
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .contains(&signal.child_sid);
                // Unwatched fleet chatter and watched mid-turn narration
                // create no gateway-lock traffic. The child pump already
                // mirrored narration into its ledger; only a vendor turn
                // boundary can notify a parent.
                if !watched || !signal.boundary {
                    return;
                }
                Self::deliver_delegation_signal_shared(Arc::clone(gateway), signal).await;
            }
        }
    }

    /// v0.9.0 W2 (F7) — startup (or on-demand) reconcile of the durable
    /// delegation requests: deliver every completed child turn that was NOT yet
    /// notified while the daemon was down, exactly once (deduped by
    /// `notified_turns`). LOCK DISCIPLINE: snapshot the project set under the
    /// lock, do all fs IO (scan `delegation.json` + read `turns.jsonl`) OFF the
    /// lock, then seed the mirror + deliver UNDER the lock. A second reconcile
    /// over the same state delivers nothing (the turns are now recorded).
    ///
    /// Rebinding is by IDENTITY: a durable turn row carries the EXECUTION turn
    /// id it ran under, and a request carries the one it was bound to, so an
    /// older answer can never be handed to a newer request. A request whose
    /// turn produced no row stays outstanding — its parked line survives in the
    /// adapter's own mirror and replays on the next life.
    pub async fn reconcile_delegations(gateway: Arc<tokio::sync::Mutex<Self>>) {
        // snapshot-under-lock: the project (slug → dir) set.
        let projects: Vec<(String, PathBuf)> = {
            let gw = gateway.lock().await;
            gw.projects
                .iter()
                .map(|(s, p)| (s.clone(), p.clone()))
                .collect()
        };
        // IO-off-lock: scan every project's requests + transcripts.
        let mut seeds: Vec<(String, DelegationMirror)> = Vec::new();
        let mut pending: Vec<crate::delegation::DelegationSignal> = Vec::new();
        for (slug, dir) in &projects {
            for (child_sid, mut store) in patele_harness::scan_delegation_requests(dir) {
                let (vendor, host) =
                    patele_harness::execution::session_meta::read_session_meta(dir, &child_sid)
                        .map(|m| (m.vendor, m.host))
                        .unwrap_or((AgentVendor::Pi, "local".to_string()));
                let all_turns =
                    patele_harness::execution::turns_mirror::read_all_turns(dir, &child_sid)
                        .unwrap_or_default();
                // The record's binding is a hint until the transcript agrees
                // with it: a vendor continuation moves a request onto a new
                // turn, and that move can lag the turn it moved onto.
                repair_continuation_bindings(&mut store, &all_turns);
                seeds.push((
                    child_sid.clone(),
                    DelegationMirror {
                        generation: 0,
                        slug: slug.clone(),
                        project_dir: dir.clone(),
                        store: store.clone(),
                        // The waiter that may have been blocking on this child
                        // died with the previous daemon; the reloaded requests
                        // notify normally.
                        request_waits: HashMap::new(),
                        read_waits: HashMap::new(),
                        delivering_now: HashSet::new(),
                        suppressed: HashSet::new(),
                        provisional: HashMap::new(),
                    },
                ));
                pending.extend(stranded_boundary_signals(
                    &child_sid, &store, &all_turns, vendor, &host,
                ));
            }
        }
        // apply-under-lock: seed the mirror (never clobber a fresher live entry),
        // then deliver each missed turn (deliver re-checks notified_turns).
        {
            let mut gw = gateway.lock().await;
            for (child, mirror) in seeds {
                gw.delegation_watch_set
                    .write()
                    .unwrap()
                    .insert(child.clone());
                gw.delegations.entry(child).or_insert(mirror);
            }
        }
        for signal in pending {
            Self::deliver_delegation_signal_shared(Arc::clone(&gateway), signal).await;
        }
    }

    /// Submit a user-text turn to a session addressed by `sid` (W5b).
    /// Looks the session up by id (not by current-chat routing), resolves its
    /// project owner's concrete frontend as `reply_to`, then submits via the
    /// owning adapter. The lock is held only across the (fast) `submit_turn`
    /// send-keys / RPC; the long turn streams asynchronously through the event
    /// pump. Returns the submitted [`patele_harness::TurnId`]'s inner string.
    pub async fn submit_to_sid(&mut self, sid: &str, text: String) -> Result<String> {
        self.submit_to_sid_with_origin(sid, text, TurnOrigin::Internal)
            .await
    }

    /// Lock-narrowed A2A submit. The queue deadline covers registry waits up to
    /// the vendor phase; the existing submit timeout starts only around the
    /// vendor RPC itself.
    pub async fn submit_to_sid_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        text: String,
        deadline: GatewayDeadline,
    ) -> Result<String> {
        Self::submit_to_sid_shared_with_intent(
            gateway,
            sid,
            text,
            TurnIntent::from_origin(TurnOrigin::Internal),
            None,
            deadline,
        )
        .await
        .map(|receipt| receipt.turn_id)
    }

    /// The same A2A submit, keeping the adapter's full receipt: which turn the
    /// message runs in, what the adapter did with it, and where in the queue it
    /// sits. The dispatch path needs all three to bind a delegation request and
    /// to tell its caller the truth (issue #201).
    /// `routing` is the dispatcher's choice, not the origin's: a parent tasking
    /// a child steers by default (`Inject`, the same channel a human IM message
    /// takes) and asks for a distinct FIFO follow-up turn with `Queue`. The
    /// ORIGIN stays internal either way — nobody in the child's own chat asked
    /// this question, so its answer must not be pushed at them.
    pub async fn submit_to_sid_receipt_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        text: String,
        routing: TurnRouting,
        request_id: Option<&str>,
        deadline: GatewayDeadline,
    ) -> Result<TurnReceipt> {
        Self::submit_to_sid_shared_with_intent(
            gateway,
            sid,
            text,
            TurnIntent::routed(TurnOrigin::Internal, routing),
            request_id,
            deadline,
        )
        .await
    }

    /// Lock-narrowed web submit. Gateway control commands retain their
    /// synchronous command path; ordinary turns use the shared unlocked RPC.
    pub async fn submit_web_sid_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        text: String,
        web_chat_id: &str,
        deadline: GatewayDeadline,
    ) -> Result<String> {
        if text.trim_start().starts_with('/') {
            let is_gateway_control = parse_session_directive(&text).is_none();
            if is_gateway_control {
                return deadline
                    .lock(&gateway)
                    .await?
                    .submit_web_sid(sid, text, web_chat_id)
                    .await;
            }
        }
        Self::submit_to_sid_shared_with_intent(
            gateway,
            sid,
            text,
            TurnIntent::from_origin(TurnOrigin::User),
            None,
            deadline,
        )
        .await
        .map(|receipt| receipt.turn_id)
    }

    async fn submit_to_sid_shared_with_intent(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        text: String,
        intent: TurnIntent,
        request_id: Option<&str>,
        deadline: GatewayDeadline,
    ) -> Result<TurnReceipt> {
        let origin = intent.origin;
        // Resolve the reply route and cold-resume an absent entry without
        // holding the registry over the vendor handshake. The route is the
        // owner-derived one with the session's thread kept, so the resume
        // re-points nothing but the thread the session already lives in.
        let absent_resume_target = {
            let guard = deadline.lock(&gateway).await?;
            if guard.sessions.contains_key(sid) {
                None
            } else if let Ok((slug, _, meta)) = guard.find_meta_for_sid(sid) {
                Some(guard.owner_reply_target_for_meta(&slug, &meta))
            } else {
                return Err(anyhow!("unknown session: {sid}"));
            }
        };
        if let Some(reply_to) = absent_resume_target {
            if let Err(err) = Self::resume_stopped_session_shared_as(
                Arc::clone(&gateway),
                sid,
                reply_to.clone(),
                None,
                deadline,
            )
            .await
            {
                if is_body_detached_error(&err) {
                    // One sid, one body: queue behind the detached body and
                    // tell the caller (receipt over the session's SSE, handle
                    // back to the API/MCP caller).
                    let guard = deadline.lock(&gateway).await?;
                    let (receipt, id) = guard.queue_behind_detached_body(
                        sid, &text, &reply_to, false, intent, request_id,
                    )?;
                    guard.emit_sid_answer(sid, 0, receipt);
                    return Ok(TurnReceipt::opaque(id, true));
                }
                return Err(err);
            }
        }

        if let Some(directive) = parse_session_directive(&text) {
            let needs_resume = deadline
                .lock(&gateway)
                .await?
                .sessions
                .get(sid)
                .is_some_and(|session| !session.adapter.thread_is_live(&session.thread));
            if needs_resume {
                Self::resume_dead_session_shared_with_deadline(Arc::clone(&gateway), sid, deadline)
                    .await?;
            }
            let replies = Self::dispatch_directive_shared(
                Arc::clone(&gateway),
                sid,
                directive,
                origin,
                deadline,
            )
            .await?;
            let guard = gateway.lock().await;
            for (index, reply) in replies.into_iter().enumerate() {
                guard.emit_sid_answer(sid, index, reply);
            }
            return Ok(TurnReceipt::opaque(format!("directive:{sid}"), false));
        }

        let mut attempt = 0u8;
        loop {
            attempt += 1;
            let plan = {
                let mut guard = deadline.lock(&gateway).await?;
                let needs_resume = guard
                    .sessions
                    .get(sid)
                    .is_some_and(|session| !session.adapter.thread_is_live(&session.thread));
                if needs_resume {
                    drop(guard);
                    Self::resume_dead_session_shared_with_deadline(
                        Arc::clone(&gateway),
                        sid,
                        deadline,
                    )
                    .await?;
                    let mut guard = deadline.lock(&gateway).await?;
                    guard.plan_unlocked_turn(sid, text.clone(), intent)?
                } else {
                    guard.plan_unlocked_turn(sid, text.clone(), intent)?
                }
            };
            deadline.ensure_vendor_phase_can_start()?;
            if plan.prime_tool_surface {
                let _ = tokio::time::timeout(
                    TOOL_FACE_PRIME_TIMEOUT,
                    plan.session
                        .adapter
                        .rebuild_tool_surface(&plan.session.thread),
                )
                .await;
            }
            let submit_wait = gateway_submit_timeout_duration();
            let outcome = tokio::time::timeout(
                submit_wait,
                plan.session.adapter.submit_turn_routed(
                    &plan.session.thread,
                    TurnInput::UserText(text.clone()),
                    plan.requested_routing,
                ),
            )
            .await;
            let submitted = match outcome {
                Err(_) => {
                    return Err(GatewayRequestError::VendorSubmitTimeout {
                        sid: sid.to_string(),
                    }
                    .into())
                }
                Ok(Err(HarnessError::ThreadDied(_detail))) if attempt == 1 => {
                    Self::resume_dead_session_shared_with_deadline(
                        Arc::clone(&gateway),
                        sid,
                        deadline,
                    )
                    .await?;
                    continue;
                }
                Ok(Err(HarnessError::ThreadDied(detail))) => {
                    return Err(GatewayRequestError::VendorChannelClosed {
                        sid: sid.to_string(),
                        detail,
                    }
                    .into())
                }
                Ok(Err(error)) => return Err(error.into()),
                Ok(Ok(submitted)) => submitted,
            };
            return Self::commit_unlocked_turn(gateway, plan, submitted).await;
        }
    }

    async fn dispatch_directive_shared(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        directive: Directive,
        origin: TurnOrigin,
        deadline: GatewayDeadline,
    ) -> Result<Vec<String>> {
        let (
            chat,
            session,
            generation,
            start_visible_events,
            project_paths,
            event_sink,
            pending,
            reply_wait,
        ) = {
            let guard = deadline.lock(&gateway).await?;
            let session = guard
                .sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| anyhow!("current session missing: {sid}"))?;
            let chat = guard.owner_reply_target(&session);
            if addresses_before_submit(origin, session_turn_in_flight(&session)) {
                if let Ok(mut target) = session.reply_to.lock() {
                    *target = chat.clone();
                }
            }
            (
                chat,
                session.clone(),
                session.generation,
                session.visible_events.load(Ordering::SeqCst),
                guard.project_paths.clone(),
                guard.event_sink.clone(),
                Arc::clone(&guard.pending),
                guard.reply_wait,
            )
        };
        deadline.ensure_vendor_phase_can_start()?;
        let original = directive.clone();
        let submit_wait = gateway_submit_timeout_duration();
        let outcome = tokio::time::timeout(
            submit_wait,
            session.adapter.handle_directive(&session.thread, directive),
        )
        .await
        .map_err(|_| GatewayRequestError::VendorSubmitTimeout {
            sid: sid.to_string(),
        })?
        .map_err(|error| match error {
            HarnessError::ThreadDied(detail) => GatewayRequestError::VendorChannelClosed {
                sid: sid.to_string(),
                detail,
            }
            .into(),
            other => anyhow::Error::from(other),
        })?;

        {
            let guard = gateway.lock().await;
            let matches = guard
                .sessions
                .get(sid)
                .is_some_and(|current| current.generation == generation);
            if !matches {
                return Err(GatewayRequestError::SessionGenerationConflict(sid.to_string()).into());
            }
        }

        match outcome {
            DirectiveOutcome::Turn(turn_id) => {
                // Running, not queued — see `dispatch_directive`.
                address_submission(
                    &session,
                    &turn_id.0,
                    origin,
                    TurnDisposition::Started,
                    &chat,
                );
                if !session.protocol.is_terminal() {
                    if let Some(paths) = project_paths.as_ref() {
                        let event = patele_core::progress::build_chat_turn_user_prompt_event(
                            &session.role,
                            &session.id,
                            &turn_id.0,
                            "",
                        );
                        if let Err(error) = patele_core::progress::append_event(
                            &paths.progress_jsonl(&session.project),
                            &event,
                        ) {
                            tracing::warn!(session = %session.id, %error,
                                "failed to append directive turn progress");
                        }
                    }
                }
                if event_sink.is_some() {
                    if !gateway_turn_timeout_duration().is_zero() {
                        if let Ok(mut watch) = session.watched_turn.lock() {
                            *watch = Some((turn_id.0.clone(), start_visible_events));
                        }
                    }
                    Ok(Vec::new())
                } else {
                    let mut events = session.adapter.events(&session.thread);
                    while let Ok(Some(event)) =
                        tokio::time::timeout(reply_wait, events.next()).await
                    {
                        if let Some(text) = event_text(&event) {
                            return Ok(vec![text]);
                        }
                    }
                    Ok(vec![format!("submitted turn {}", turn_id.0)])
                }
            }
            DirectiveOutcome::Done { receipt } => {
                // Persist a successful model / effort switch (mirrors
                // `dispatch_directive`); the web-menu leg relies on it. Gated so
                // a non-tuning directive keeps this lock-free — the shared
                // variant's whole point is to not hold the gateway lock across
                // the vendor handshake.
                if matches!(original.name.as_str(), "model" | "effort" | "thinking")
                    && !original.args.is_empty()
                {
                    let guard = gateway.lock().await;
                    guard.persist_directive_tuning(sid, &original)?;
                }
                Ok(vec![receipt])
            }
            DirectiveOutcome::Rejected { reason } => Ok(vec![reason]),
            DirectiveOutcome::Redirect { hint } => Ok(vec![hint]),
            DirectiveOutcome::NeedsChoice(prompt) => {
                let key = pending_key(&chat, sid);
                let expires_at = Instant::now() + gateway_pending_ttl();
                let _evicted = pending.lock().await.register(
                    key,
                    prompt.clone(),
                    InteractionOrigin::Directive {
                        session_id: sid.to_string(),
                        directive: original,
                    },
                    expires_at,
                );
                let body = render_choice_text(&prompt);
                if let Some(tx) = event_sink {
                    let _ = tx.send(GatewayEvent {
                        interim: false,
                        id: format!("gateway-choice-{sid}-{}", prompt.token),
                        channel: chat.channel,
                        chat_id: chat.chat_id,
                        thread_ts: chat.thread,
                        content: body,
                        kind: GatewayEventKind::Answer,
                        attachments: Vec::new(),
                        options: to_message_options(&prompt),
                        status: None,
                        sid: Some(sid.to_string()),
                        slug: Some(session.project),
                    });
                    Ok(Vec::new())
                } else {
                    Ok(vec![body])
                }
            }
        }
    }

    fn plan_unlocked_turn(
        &mut self,
        sid: &str,
        user_text: String,
        intent: TurnIntent,
    ) -> Result<UnlockedTurnPlan> {
        let origin = intent.origin;
        let session = self
            .sessions
            .get(sid)
            .cloned()
            .ok_or_else(|| anyhow!("current session missing: {sid}"))?;
        // Owner-derived, with the session's thread kept: an internal turn's
        // answer (a delegation completion notification) belongs in the thread
        // the session lives in, where it is that thread's focus.
        let reply_route = self.owner_reply_target(&session);
        let was_in_flight = session_turn_in_flight(&session);
        // An internal line arriving mid-turn is not installed yet: the running
        // turn may be someone else's question, and still owes them its answer.
        // The commit books it by what the adapter did with it (#242).
        if addresses_before_submit(origin, was_in_flight) {
            if let Ok(mut target) = session.reply_to.lock() {
                *target = reply_route.clone();
            }
        }
        let prior_steered = session.steered_this_turn.load(Ordering::SeqCst);
        let requested_routing = intent.routing;
        let provisional_inject = was_in_flight && requested_routing == TurnRouting::Inject;
        if !was_in_flight {
            session.steered_this_turn.store(false, Ordering::SeqCst);
            if let Ok(mut started) = session.turn_started_at.lock() {
                *started = Some(Instant::now());
            }
        } else if provisional_inject {
            session.steered_this_turn.store(true, Ordering::SeqCst);
        }
        let project_dir = self
            .projects
            .get(&session.project)
            .cloned()
            .ok_or_else(|| anyhow!("unknown project: {}", session.project))?;
        Ok(UnlockedTurnPlan {
            generation: session.generation,
            start_visible_events: session.visible_events.load(Ordering::SeqCst),
            prime_tool_surface: !session.tool_face_primed.swap(true, Ordering::SeqCst),
            session,
            project_dir,
            project_paths: self.project_paths.clone(),
            session_catalog: Arc::clone(&self.session_catalog),
            has_event_sink: self.event_sink.is_some(),
            origin,
            reply_route,
            user_text,
            requested_routing,
            provisional_inject,
            prior_steered,
            reply_wait: self.reply_wait,
        })
    }

    async fn commit_unlocked_turn(
        gateway: Arc<tokio::sync::Mutex<Self>>,
        plan: UnlockedTurnPlan,
        mut submitted: patele_harness::TurnSubmission,
    ) -> Result<TurnReceipt> {
        {
            let guard = gateway.lock().await;
            let Some(current) = guard.sessions.get(&plan.session.id) else {
                return Err(GatewayRequestError::SessionGenerationConflict(
                    plan.session.id.clone(),
                )
                .into());
            };
            if current.generation != plan.generation {
                return Err(GatewayRequestError::SessionGenerationConflict(
                    plan.session.id.clone(),
                )
                .into());
            }
            if submitted.disposition == TurnDisposition::Started {
                if let Ok(mut started) = current.turn_started_at.lock() {
                    *started = Some(Instant::now());
                }
                current.steered_this_turn.store(false, Ordering::SeqCst);
            } else if plan.provisional_inject && submitted.disposition == TurnDisposition::Queued {
                current
                    .steered_this_turn
                    .store(plan.prior_steered, Ordering::SeqCst);
            }
            address_submission(
                current,
                &submitted.turn_id.0,
                plan.origin,
                submitted.disposition,
                &plan.reply_route,
            );
        }

        Self::mirror_unlocked_user_turn(&plan, &submitted.input_id);
        Self::open_unlocked_turn_progress(&plan, &submitted.turn_id.0);
        // The fence moves to the RECEIPT rather than being dropped here: the
        // dispatch path still has to bind a delegation request to this turn,
        // and a boundary that lands before that binding is durable strands the
        // request unbound forever (issue #201). A caller with nothing left to
        // record releases it by dropping the receipt.
        if plan.has_event_sink {
            if !gateway_turn_timeout_duration().is_zero()
                && submitted.disposition != TurnDisposition::Queued
            {
                if let Ok(mut watch) = plan.session.watched_turn.lock() {
                    *watch = Some((submitted.turn_id.0.clone(), plan.start_visible_events));
                }
            }
        } else {
            let mut events = plan.session.adapter.events(&plan.session.thread);
            let _ = tokio::time::timeout(plan.reply_wait, events.next()).await;
        }
        Ok(TurnReceipt::from_submission(&mut submitted))
    }

    fn mirror_unlocked_user_turn(plan: &UnlockedTurnPlan, input_id: &str) {
        if plan.user_text.is_empty() {
            return;
        }
        if let Some(mut meta) = plan.session_catalog.get(&plan.session.id) {
            if meta.meta.title.is_none() {
                if let Some(candidate) = truncate_title(&plan.user_text) {
                    if apply_title(&mut meta.meta, candidate, TitleSource::Auto) {
                        let _ = plan.session_catalog.write(&plan.project_dir, &meta.meta);
                    }
                }
            }
        }
        let record = patele_harness::execution::turns_mirror::TurnRecord {
            exec_turn_id: None,
            turn_id: input_id.to_string(),
            ts: chrono::Utc::now(),
            vendor: vendor_str(plan.session.vendor).to_string(),
            role: plan.session.role.clone(),
            user: plan.user_text.clone(),
            assistant: String::new(),
            usage: serde_json::Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
            conclusion: None,
            continues_exec_turn: None,
        };
        if let Err(error) = patele_harness::execution::turns_mirror::append_turn(
            &plan.project_dir,
            &plan.session.id,
            &record,
        ) {
            tracing::warn!(session = %plan.session.id, %error, "failed to mirror unlocked user turn");
        }
    }

    fn open_unlocked_turn_progress(plan: &UnlockedTurnPlan, turn_id: &str) {
        if plan.session.protocol.is_terminal() {
            return;
        }
        let Some(paths) = plan.project_paths.as_ref() else {
            return;
        };
        let event = patele_core::progress::build_chat_turn_user_prompt_event(
            &plan.session.role,
            &plan.session.id,
            turn_id,
            &plan.user_text,
        );
        if let Err(error) = patele_core::progress::append_event(
            &paths.progress_jsonl(&plan.session.project),
            &event,
        ) {
            tracing::warn!(session = %plan.session.id, %error, "failed to append unlocked turn progress");
        }
    }

    async fn submit_to_sid_with_origin(
        &mut self,
        sid: &str,
        text: String,
        origin: TurnOrigin,
    ) -> Result<String> {
        // Same core as the IM `submit_to_current` path (parity by construction):
        // a single-line `/command` is a session directive, everything else a
        // turn. Project ownership selects the concrete reply frontend; an empty
        // `message_id` and a web target suppress the IM-only 👀 ack reaction.
        let reply_to = if let Some(session) = self.sessions.get(sid) {
            self.owner_reply_target(session)
        } else if let Ok((slug, _, meta)) = self.find_meta_for_sid(sid) {
            self.owner_reply_target_for_meta(&slug, &meta)
        } else {
            web_api_chat()
        };
        match self
            .submit_resolved(
                &reply_to,
                sid,
                "",
                text,
                TurnIntent::from_origin(origin),
                false,
            )
            .await?
        {
            // A turn's answer streams over the pump → SSE; hand back the turn id
            // so a `agent` caller can `agent_read{since: id}`.
            SubmitResult::Turn { id, .. } => Ok(id),
            // A directive's synchronous receipt (e.g. "已切换 model → opus") has
            // no turn id, and the POST already returned 202 — so deliver it over
            // the session's SSE stream as an Answer keyed on `sid`, the web peer
            // of the IM handler sending submit_to_current's returned Vec back.
            SubmitResult::Directive(replies) => {
                for (i, reply) in replies.into_iter().enumerate() {
                    self.emit_sid_answer(sid, i, reply);
                }
                Ok(format!("directive:{sid}"))
            }
            // Queued behind a detached body: the receipt goes over SSE like a
            // directive receipt; the caller gets the queue handle.
            SubmitResult::Queued { receipt, id } => {
                self.emit_sid_answer(sid, 0, receipt);
                Ok(id)
            }
        }
    }

    /// Web interactive submit for a per-`sid` chat. Mirrors the IM
    /// [`handle_message`](Self::handle_message) control-command face so the web
    /// input box behaves exactly like IM (three-surface parity): a **gateway**
    /// control command (`/status`, `/sessions`, `/help`, `/projects`, `/new`,
    /// `/role`, …) is handled here and its reply delivered over the session's
    /// SSE stream (like a directive receipt); a **vendor** directive (`/model`,
    /// `/compact`, `/clear`, …) and plain text fall through to
    /// [`submit_to_sid`](Self::submit_to_sid) unchanged.
    ///
    /// Regression fix: `/status` from the web console used to reach the vendor
    /// verbatim → "/status isn't available in this environment".
    ///
    /// Every web identity gets the same control face. `web_chat_id` is the
    /// caller's own web frontend chat (`Identity::web_chat_id`: `web-api` for
    /// the admin, the tenant id otherwise), so the commands run as THAT
    /// principal — `Self::principal` resolves it to Operator or Tenant and the
    /// fleet renders filter through the one shared visibility policy, exactly
    /// as the tenant's own IM bot does. A tenant used to fall through to the
    /// vendor here (Pi queued `/status` behind the running turn) on the
    /// stale premise that the IM ACL was coarser than the web's.
    /// A2A `agent` keeps calling `submit_to_sid` directly, so
    /// agent→agent routing is deliberately never given the human control face.
    pub async fn submit_web_sid(
        &mut self,
        sid: &str,
        text: String,
        web_chat_id: &str,
    ) -> Result<String> {
        if text.trim_start().starts_with('/') {
            let chat = ChatKey::new("web", web_chat_id, web_chat_id);
            // Web navigates by URL, so the POST's `sid` is the authoritative
            // focus: point the caller's web chat at this session (+ its
            // project) so `/status`/`/sessions` render THIS session in depth,
            // matching the IM current-session semantics. A released session
            // is focused too — `/status` renders it from its persisted facts.
            if let Some(project) = self.project_slug_for_sid(sid) {
                self.current_project.set(&chat, project);
                self.focus_session(&chat, sid);
            }
            if let Some(reply) = self.handle_command(&chat, &text).await? {
                self.emit_sid_answer(sid, 0, reply);
                return Ok(format!("command:{sid}"));
            }
        }
        self.submit_to_sid_with_origin(sid, text, TurnOrigin::User)
            .await
    }

    /// Deliver one synchronous directive receipt to a web session's SSE stream
    /// as an `Answer` event keyed on `sid` (the per-`sid` SSE filter). The web
    /// peer of the IM handler sending a `submit_to_current` reply back over the
    /// channel; `nanos`+`i` keep the outbound id unique.
    fn emit_sid_answer(&self, sid: &str, i: usize, content: String) {
        let chat = web_api_chat();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!("gateway-directive-{sid}-{nanos}-{i}"),
            channel: chat.channel.clone(),
            chat_id: chat.chat_id.clone(),
            thread_ts: None,
            content,
            kind: GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: self.sessions.get(sid).map(|s| s.project.clone()),
        });
    }

    /// Stop the session addressed by `sid` (W5b). Mirrors the
    /// `switch_current_role` teardown: abort
    /// the event pump, `close_thread` on the owning adapter, drop the
    /// session record, clear any `current_session` route that pointed at
    /// it, record the stop in `meta.json`, then persist. A missing tmux pane
    /// inside `close_thread` is tolerated (adapter close is idempotent). Never
    /// file-purges — deregister-only, per the locked W5b decision.
    ///
    /// This is the ONLY thing that ends a session. It works on a RELEASED sid
    /// too (a session patele holds no process for right now): there is no
    /// thread to close, but the user's "stop" is still a real decision and has
    /// to stick — otherwise the very next message would resume it again. So a
    /// released sid records `stopped_at`, drops routes and broadcasts the same
    /// lifecycle frame the live path does. Idempotent: stopping an
    /// already-stopped sid is `Ok`. Only a genuinely unknown sid (no live
    /// entry, no detached body, no `meta.json`) is an error, so the API can
    /// still 404.
    /// The one public door for an explicit stop: take the child's claim, stop
    /// the process, and make the record of what that cut short DURABLE.
    ///
    /// Claim BEFORE the gateway lock — the claim-then-lock order every writer
    /// of `delegation.json` keeps, because a `&mut Gateway` awaiting a claim
    /// somebody else holds while they wait for the gateway lock is a deadlock.
    /// Every stop entry point that can reach an `Arc` uses this one; the ones
    /// that cannot still discharge their [`PendingSettlement`] through
    /// `Self::flush_settlement_detached`, so no path leaves a settlement in
    /// memory only.
    pub async fn stop_session_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Result<StopOutcome> {
        // The whole stop runs on its own task: a caller that goes away
        // mid-kill (a web client disconnecting drops this future) must not
        // leave a body ended but its session never stopped — marked
        // `stopping` forever, with messages queued behind a dead process.
        let gateway = Arc::clone(gateway);
        let sid = sid.to_string();
        tokio::spawn(async move { Self::stop_session_owned(&gateway, &sid).await })
            .await
            .unwrap_or_else(|join| Err(anyhow!("stop task failed: {join}")))
    }

    /// Persist a model switch to the session's durable record — the patele
    /// half of `/model <id>`. `meta.model` (what a resume replays) and
    /// `meta.observed_model` (what the UI shows) both move to the new id, and
    /// `model_pinned_generation` is stamped with `generation` so a
    /// `status.json` written by a retired thread can never outrank it
    /// ([`respawn_tuning`] prefers a recent observation). Shared by the
    /// directive-dispatch choke points (IM + web) and the web route's
    /// record-only path, so a switch from EITHER door survives idle-release /
    /// restart.
    fn persist_model_pick(
        &self,
        session_id: &str,
        model: &str,
        generation: Option<u64>,
    ) -> Result<()> {
        let (_, project_dir, mut meta) = self.find_meta_for_sid(session_id)?;
        meta.model = Some(model.to_string());
        meta.observed_model = Some(model.to_string());
        meta.model_pinned_generation = generation;
        meta.last_active = chrono::Utc::now().to_rfc3339();
        self.persist_session_meta(&project_dir, &meta)
    }

    /// Persist a thinking-level switch to the durable record — the patele
    /// half of `/effort <level>`. `respawn_tuning` prefers the OBSERVED effort
    /// from `status.json` over meta, so the snapshot is updated too, otherwise
    /// the next resume would quietly replay the level the session used to run
    /// at. Shared by both doors like [`Self::persist_model_pick`].
    fn persist_effort_pick(&self, session_id: &str, effort: &str) -> Result<()> {
        let (_, project_dir, mut meta) = self.find_meta_for_sid(session_id)?;
        meta.effort = Some(effort.to_string());
        meta.last_active = chrono::Utc::now().to_rfc3339();
        if let Some(mut status) =
            patele_harness::execution::session_status::read_status_file(&project_dir, session_id)
        {
            status.effort = Some(effort.to_string());
            patele_harness::execution::session_status::write_status_file(
                &project_dir,
                session_id,
                &status,
            );
        }
        self.persist_session_meta(&project_dir, &meta)
    }

    /// Persist the tuning a directive just applied (model / effort), so a
    /// switch from IM or web survives idle-release / restart. Only a concrete
    /// value (non-empty args) is recorded — the empty-args form is a PICKER,
    /// not a switch, and the vendor default has no id to send. A directive
    /// that isn't tuning (or was rejected) records nothing.
    fn persist_directive_tuning(&self, session_id: &str, directive: &Directive) -> Result<()> {
        match directive.name.as_str() {
            "model" if !directive.args.is_empty() => {
                let generation = self.sessions.get(session_id).map(|s| s.generation);
                self.persist_model_pick(session_id, &directive.args, generation)
            }
            "effort" | "thinking" if !directive.args.is_empty() => {
                self.persist_effort_pick(session_id, &directive.args)
            }
            _ => Ok(()),
        }
    }

    /// `POST /api/v1/sessions/{sid}/model` — switch ONE session's model in
    /// place and PERSIST the pick.
    ///
    /// The vendor is the only thing that can say whether an id is real, so the
    /// switch is the ordinary `/model <id>` directive (which the adapter maps
    /// to `set_model` and then verifies against the vendor's own state). The
    /// patele half is the record: `meta.model` (what a resume replays) and
    /// `meta.observed_model` (what the UI shows) both move to the new id, and
    /// `model_pinned_generation` is stamped with this thread's generation so a
    /// `status.json` written by the retired thread can never outrank it
    /// ([`respawn_tuning`] prefers a recent observation).
    ///
    /// A session that is not resident is NOT spawned just to change a string:
    /// the pick is recorded and the next resume spawns at it.
    pub async fn set_session_model_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        model: &str,
        web_chat_id: &str,
        deadline: GatewayDeadline,
    ) -> Result<ModelSwitch> {
        let model = model.trim().to_string();
        if model.is_empty() {
            anyhow::bail!("model must not be empty");
        }
        let applied = {
            let guard = deadline.lock(gateway).await?;
            guard.sessions.contains_key(sid)
        };
        if applied {
            // `dispatch_directive_shared` persists `meta.model` on a successful
            // switch, so the live leg only submits the directive.
            Self::submit_web_sid_shared(
                Arc::clone(gateway),
                sid,
                format!("/model {model}"),
                web_chat_id,
                deadline,
            )
            .await?;
        } else {
            // Not resident: record the pick without spawning just to change a
            // string — the next resume spawns at it.
            let guard = gateway.lock().await;
            guard.persist_model_pick(sid, &model, None)?;
        }
        Ok(ModelSwitch { model, applied })
    }

    /// `POST /api/v1/sessions/{sid}/effort` — switch ONE session's thinking
    /// level in place and PERSIST the pick.
    ///
    /// Pi owns the ladder (`get_available_thinking_levels`) and validates every
    /// value itself: the switch is the ordinary `/effort <level>` directive,
    /// which the adapter applies and then re-reads `get_state`, so a level the
    /// model does not support fails here instead of silently running the old
    /// one. The patele half is the record: `meta.effort` (what a resume
    /// replays) and the persisted `status.json` effort (which a re-spawn
    /// prefers over meta) both move, so a release/restart resumes at the level
    /// the user picked.
    ///
    /// The vendor's default ("no explicit level") is a SPAWN-time concept —
    /// there is no id to send — so an empty value is rejected rather than
    /// silently mapped onto some level.
    pub async fn set_session_effort_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
        effort: &str,
        web_chat_id: &str,
        deadline: GatewayDeadline,
    ) -> Result<EffortSwitch> {
        let effort = effort.trim().to_string();
        if effort.is_empty() {
            anyhow::bail!("effort must not be empty");
        }
        let applied = {
            let guard = deadline.lock(gateway).await?;
            guard.sessions.contains_key(sid)
        };
        if applied {
            // `dispatch_directive_shared` persists `meta.effort` + the
            // `status.json` snapshot on a successful switch.
            Self::submit_web_sid_shared(
                Arc::clone(gateway),
                sid,
                format!("/effort {effort}"),
                web_chat_id,
                deadline,
            )
            .await?;
        } else {
            // Not resident: record the pick (and the snapshot) without
            // spawning just to change a string.
            let guard = gateway.lock().await;
            guard.persist_effort_pick(sid, &effort)?;
        }
        Ok(EffortSwitch { effort, applied })
    }

    /// `DELETE /api/v1/sessions/{sid}` — delete the session: its records, its
    /// vendor context AND the session record itself.
    ///
    /// This is the destructive one, and it is what a user means by "delete
    /// this chat" (owner 2026-12-17: a list entry has to disappear with it).
    /// What goes:
    /// - the vendor process — fenced out of the live map and closed; a body
    ///   left over from an earlier daemon (detached) is ended the same way, so
    ///   nothing can write after the removal;
    /// - the whole `chat/<sid>/` directory: `meta.json` (the session record),
    ///   `turns.jsonl` (every surface's transcript), `steps.jsonl`, the Pi
    ///   sidecar `pi-state.json` (so nothing can resume the old context) and
    ///   the `status.json` snapshot;
    /// - the in-memory traces: catalog entry, minted principal, focus routes.
    ///
    /// The project's own ledger (`progress.jsonl`, cost rows) is NOT touched —
    /// spend that already happened stays accounted. Pi's native session file is
    /// the user's own data and is left on disk.
    pub async fn delete_session_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Result<()> {
        let fenced = {
            let mut guard = gateway.lock().await;
            match guard.sessions.get(sid).map(|s| s.generation) {
                Some(generation) => guard.fence_out_session(sid, generation),
                None => None,
            }
        };
        if let Some((_slug, adapter, thread)) = fenced {
            if let Err(error) = adapter.close_thread(&thread).await {
                tracing::warn!(%sid, %error, "delete: closing the session process failed");
            }
        } else if let Err(error) = Self::end_detached_body_shared(gateway, sid, "deleting").await {
            tracing::debug!(%sid, %error, "delete: no detached body to end");
        }
        let (project_dir, adopted_pi_id) = {
            let guard = gateway.lock().await;
            let (_slug, dir, meta) = guard.find_meta_for_sid(sid)?;
            // A session adopted from a Pi native transcript leaves Pi's own
            // file on disk; tombstone its id so the next history listing does
            // not resurrect the deleted entry from that file.
            let adopted_pi_id = std::fs::read_to_string(
                dir.join(".patele")
                    .join("chat")
                    .join(sid)
                    .join("pi-state.json"),
            )
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                value
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .filter(|id| id != &format!("patele-{sid}"))
            .or_else(|| {
                (meta.origin == SessionOrigin::Adopted && !meta.vendor_uuid.is_empty())
                    .then(|| meta.vendor_uuid.clone())
            });
            (dir, adopted_pi_id)
        };
        if let Some(pi_id) = adopted_pi_id.as_deref() {
            record_deleted_pi_session(&project_dir, pi_id);
        }
        let chat = patele_harness::execution::turns_mirror::chat_dir(&project_dir, sid);
        match std::fs::remove_dir_all(&chat) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                // Report it: a session that still has its meta.json on disk
                // would reappear in the history list, so "deleted" would be a lie.
                return Err(anyhow!(
                    "delete of {sid} failed: removing {} : {error}",
                    chat.display()
                ));
            }
        }
        let guard = gateway.lock().await;
        guard.session_catalog.forget(sid);
        guard.principals.forget(sid);
        guard.current_session.retain_values(|value| value != sid);
        guard.persist_routing()?;
        Ok(())
    }

    async fn stop_session_owned(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Result<StopOutcome> {
        let claim = Self::claim_delegation_store(gateway, sid).await;
        // A detached body is ended HERE, off the gateway lock (the kill can
        // take the whole SIGTERM grace); the stop below then finds it gone.
        if let Err(error) = Self::end_detached_body_shared(gateway, sid, "stopping").await {
            tracing::warn!(session = %sid, %error, "patele-im: stop could not end the detached body off the lock; the stop retries it");
        }
        let stopped = {
            let mut guard = crate::latency::gateway_lock(gateway, "session.stop").await;
            guard.stop_session(sid).await
        };
        let (mut outcome, settlement) = stopped?;
        // Synchronous on this door, so the caller is told the truth in the same
        // breath as `stopped:true` (issue #197 E): a durable write that failed
        // is never reported as a success.
        if let Err(error) = Self::persist_settlement_now(&claim, settlement).await {
            let error = format!("{error:#}");
            tracing::warn!(session = %sid, %error,
                "patele-im: a stop's settlement could not be made durable");
            outcome.note_settle_error(error);
        }
        Ok(outcome)
    }

    /// Stop and discharge the settlement in the BACKGROUND — the door for a
    /// `&mut Gateway` caller that has nobody to report to (a session being
    /// replaced, a project being deleted). Still durable, still under the
    /// child's claim; what it gives up is being told synchronously whether the
    /// write landed. A caller that owes somebody an answer uses
    /// [`Self::stop_session_shared`].
    pub async fn stop_session_detached(&mut self, sid: &str) -> Result<StopOutcome> {
        let (outcome, settlement) = self.stop_session(sid).await?;
        self.flush_settlement_detached(settlement);
        Ok(outcome)
    }

    /// Write a settlement under a claim the caller already holds.
    async fn persist_settlement_now(
        claim: &DelegationStoreClaim,
        settlement: PendingSettlement,
    ) -> Result<()> {
        let Some((sid, project_dir, store)) = settlement.write else {
            return Ok(());
        };
        debug_assert_eq!(claim.child_sid(), sid);
        delegation_store_io::write(&project_dir, claim, store).await
    }

    /// Discharge a settlement from a `&mut Gateway` context, which cannot await
    /// the child's claim: a `&mut Gateway` holds the gateway lock, and the
    /// claim is taken BEFORE that lock everywhere else — awaiting it here would
    /// invert the order and deadlock against any dispatch already holding it.
    ///
    /// The spawned task takes the claim and NEVER takes the gateway lock, so
    /// the order is not inverted, only deferred. The write is durable; what the
    /// caller gives up is being told synchronously whether it landed, which is
    /// why this is the flavour for a path with nobody to answer.
    fn flush_settlement_detached(&self, settlement: PendingSettlement) {
        let Some((sid, project_dir, store)) = settlement.write else {
            return;
        };
        let claims = Arc::clone(&self.spawn_claims);
        let key = Self::delegation_claim_key(&sid);
        tokio::spawn(async move {
            let _claim = claims.lock_for(&key).await;
            let guard = patele_harness::DelegationWriteGuard::for_child(&sid);
            if let Err(error) =
                patele_harness::persist_delegation_requests(&project_dir, &guard, &store)
            {
                tracing::warn!(session = %sid, %error,
                    "patele-im: a deferred settlement could not be made durable");
            }
        });
    }

    /// Stop the PROCESS. The session's identity, transcript and retained
    /// undelivered lines all survive — the stop ends a body, not a session
    /// (issue #197 E).
    ///
    /// Returns what the stop cut short: the turn that was running (recorded in
    /// `turns.jsonl` as `outcome:"interrupted"`, so `agent_read` shows a
    /// stopped session's last half-hour instead of nothing) and every request
    /// that was still outstanding, each with what became of it. EVERY stop
    /// entry point gets this — `agent_stop`, the IM `/stop`, the web session
    /// and project stops — because it happens here rather than in any one of
    /// them.
    ///
    /// The durable half comes back as a [`PendingSettlement`] the caller must
    /// discharge: mutating `delegation.json` needs that child's single-flight
    /// claim, and claims are taken BEFORE the gateway lock, so a `&mut Gateway`
    /// cannot await one without inverting the order. The token is
    /// `#[must_use]`, so "settled in memory only" is a compile error rather
    /// than a thing a new stop path can forget.
    pub async fn stop_session(&mut self, sid: &str) -> Result<(StopOutcome, PendingSettlement)> {
        // A body that outlived the previous daemon is not in the live map but
        // IS this sid's body: an explicit stop ends it (the one case the daemon
        // signals such a process — on the user's word, never on its own).
        if self.stop_detached_body(sid).await? {
            self.record_explicit_stop(sid);
            // patele held no adapter for that body, so it cannot say what the
            // turn was SAYING — but the store says which turn was running, and
            // a body that is gone will never end it. Settle it as a cut, never
            // as a completion (issue #197 E).
            return Ok(self.settle_exited_session(sid, InterruptedReason::BodyExited));
        }
        let Some(session) = self.sessions.get(sid) else {
            // Released / already stopped: patele holds no process and nothing
            // was in flight, so this cuts no turn. The requests stay exactly as
            // they are — their queue files are still on disk and still replay —
            // and the caller is TOLD what is being held rather than having it
            // silently settled (issue #197 E).
            self.stop_released_session(sid)?;
            return Ok((
                self.report_retained_requests(sid),
                PendingSettlement::nothing(),
            ));
        };
        let slug = session.project.clone();
        let thread = session.thread.clone();
        let adapter = Arc::clone(&session.adapter);
        let vendor = session.vendor;
        let role = session.role.clone();
        // Read the in-flight turn BEFORE the process is closed: after
        // `close_thread` the adapter has no live session to answer from.
        let cut = self.capture_cut_turn(session);
        // The secret dies with the session — before the close, so a racing
        // `/mcp` call from the dying child cannot slip through behind it.
        self.principals.forget(sid);
        // Abort the pump before closing so no stale pump keeps draining the
        // retired transcript (mirrors switch_current_role).
        if let Some(pump) = self.event_pumps.remove(sid) {
            pump.abort();
        }
        let _ = adapter.close_thread(&thread).await;
        self.sessions.remove(sid);
        // Drop every current-session route that pointed at this sid so a
        // chat doesn't keep addressing a dead session. (Only an EXPLICIT stop
        // does this — an idle release / capacity eviction keeps the focus so
        // the next message resumes the SAME sid.)
        self.current_session.retain_values(|v| v != sid);
        self.record_explicit_stop(sid);
        // The process is gone and the queue mirrors are final: now the record
        // of what it was doing, and what it still owed.
        let (outcome, settlement) =
            self.settle_stopped_session(sid, &slug, vendor, &role, cut, InterruptedReason::Stopped);
        self.emit_session_lifecycle(sid, &slug, "stopped", "user");
        self.persist_routing()?;
        Ok((outcome, settlement))
    }

    /// A session whose BODY is gone but which patele holds no adapter for: a
    /// detached body an explicit stop just ended. The store is the only witness
    /// of what it was running, so the cut turn comes from the request that was
    /// observed executing.
    fn settle_exited_session(
        &mut self,
        sid: &str,
        reason: InterruptedReason,
    ) -> (StopOutcome, PendingSettlement) {
        let Some((slug, vendor, role)) = self.session_resolve_any(sid).and_then(|resolved| {
            patele_harness::execution::session_meta::read_session_meta(&resolved.project_dir, sid)
                .ok()
                .map(|meta| (resolved.project, meta.vendor, meta.role))
        }) else {
            return (StopOutcome::default(), PendingSettlement::nothing());
        };
        let cut = self.cut_turn_from_store(sid);
        self.settle_stopped_session(sid, &slug, vendor, &role, cut, reason)
    }

    /// The execution turn a session was OBSERVED running, read from its durable
    /// requests. Used when no adapter can be asked — the narration is then
    /// honestly `unknown` rather than an empty string that reads as silence.
    fn cut_turn_from_store(&self, sid: &str) -> Option<CutTurn> {
        let exec_turn_id = self
            .delegations
            .get(sid)?
            .store
            .requests
            .iter()
            .find(|request| {
                request.state == patele_harness::RequestState::Executing
                    && request.turn_id.is_some()
            })
            .and_then(|request| request.turn_id.clone())?;
        Some(CutTurn {
            exec_turn_id,
            partial: None,
        })
    }

    /// Say what a session is still holding WITHOUT settling anything.
    ///
    /// An idle release, a capacity eviction and a stop of an already-released
    /// session all end no turn: the queue files are still on disk and still
    /// replay on the next resume, so terminalising their requests would report
    /// tasks as dead that are merely waiting (issue #197 E).
    fn report_retained_requests(&self, sid: &str) -> StopOutcome {
        let Some(mirror) = self.delegations.get(sid) else {
            return StopOutcome::default();
        };
        let held = self.retained_lines(&mirror.project_dir, sid);
        let mut outcome = StopOutcome {
            retained_unattributed: held.pending.unattributed,
            ..StopOutcome::default()
        };
        for request in mirror.store.outstanding() {
            outcome.undelivered.push(UndeliveredRequest {
                request_id: request.request_id.clone(),
                title: request.title.clone(),
                state: request.state.as_str(),
                delivery: delivery_word(request, &held),
                retained_in: held.holding(request),
            });
        }
        outcome
    }

    /// Snapshot the turn a stop is about to cut, while the adapter can still
    /// answer for it. `None` = nothing was running.
    fn capture_cut_turn(&self, session: &GatewaySession) -> Option<CutTurn> {
        let running = session
            .turn_started_at
            .lock()
            .map(|started| started.is_some())
            .unwrap_or(false);
        if !running {
            return None;
        }
        let partial = session.adapter.in_flight_narration(&session.thread);
        // The adapter's own id first (it knows which turn is OPEN); the
        // watchdog arm is the fallback for a channel that reports no partial.
        let exec_turn_id = partial
            .as_ref()
            .and_then(|p| p.exec_turn_id.clone())
            .or_else(|| {
                session
                    .watched_turn
                    .lock()
                    .ok()
                    .and_then(|armed| armed.as_ref().map(|(turn_id, _)| turn_id.clone()))
            })?;
        Some(CutTurn {
            exec_turn_id,
            partial,
        })
    }

    /// The half of an in-flight read that needs the gateway lock: a live
    /// session with a turn running, and the cheap clones an adapter call takes.
    ///
    /// Split out so the adapter is asked OFF the lock — see
    /// [`Self::in_flight_turn_shared`].
    fn in_flight_probe(&self, sid: &str) -> Option<InFlightProbe> {
        let session = self.sessions.get(sid)?;
        let running = session
            .turn_started_at
            .lock()
            .map(|started| started.is_some())
            .unwrap_or(false);
        if !running {
            return None;
        }
        Some(InFlightProbe {
            adapter: Arc::clone(&session.adapter),
            thread: session.thread.clone(),
            // The watchdog's armed turn — the fallback id for a channel that
            // reports no partial of its own.
            watched_turn: session
                .watched_turn
                .lock()
                .ok()
                .and_then(|armed| armed.as_ref().map(|(turn_id, _)| turn_id.clone())),
        })
    }

    /// The requests bound to `exec_turn_id` on `sid` — the second, tiny half of
    /// an in-flight read.
    fn requests_bound_to(&self, sid: &str, exec_turn_id: &str) -> Vec<String> {
        self.delegations
            .get(sid)
            .map(|mirror| {
                mirror
                    .store
                    .bound_to(exec_turn_id)
                    .map(|request| request.request_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What `sid`'s in-flight turn has said so far, for a READ — `None` when
    /// no turn is running or the session holds no process (GitHub #197 G).
    ///
    /// Read-only: it settles nothing, so a parent may look at a working child
    /// as often as it likes without changing what happens when the turn ends.
    ///
    /// LOCK DISCIPLINE (GitHub #197 G, checker): the adapter is asked with NO
    /// gateway lock held — resolve the handle under the lock, release it, call
    /// the adapter, then take the lock again for the bindings. `agent_read` is
    /// on every orchestrator's hot path, and holding the one global mutex
    /// across a vendor-side call put every route in the daemon behind whatever
    /// that call costs. Two acquisitions cannot lie in the direction that
    /// matters: a partial can only come from a session that was live in the
    /// first hold, so "narration from a session the body says is gone" is not
    /// reachable — only the harmless "the turn ended in between", which is what
    /// an absent partial already means.
    pub async fn in_flight_turn_shared(
        gateway: &Arc<tokio::sync::Mutex<Self>>,
        sid: &str,
    ) -> Option<InFlightTurn> {
        let probe = crate::latency::gateway_lock(gateway, "read.in_flight.probe")
            .await
            .in_flight_probe(sid)?;
        // ---- off the lock ----
        let partial = probe.adapter.in_flight_narration(&probe.thread);
        // The adapter's own id first (it knows which turn is OPEN); the
        // watchdog arm is the fallback for a channel that reports no partial.
        let exec_turn_id = partial
            .as_ref()
            .and_then(|p| p.exec_turn_id.clone())
            .or(probe.watched_turn)?;
        let requests = crate::latency::gateway_lock(gateway, "read.in_flight.bind")
            .await
            .requests_bound_to(sid, &exec_turn_id);
        Some(in_flight_turn_from(
            exec_turn_id,
            partial.as_ref(),
            requests,
        ))
    }

    /// Every queue file that could still be holding one of `sid`'s lines. ONE
    /// reader, so the stop receipt and `agent_read`'s request rows can never
    /// disagree about whether a task is retained.
    fn retained_lines(&self, project_dir: &Path, sid: &str) -> RetainedLines {
        RetainedLines {
            pending: crate::pending_turns::retained_pending(project_dir, sid),
        }
    }

    /// Record what the stop cut short and settle every request the child still
    /// owed. Runs once the process is gone, so the queue mirrors it reads are
    /// final.
    fn settle_stopped_session(
        &mut self,
        sid: &str,
        slug: &str,
        vendor: AgentVendor,
        role: &str,
        cut: Option<CutTurn>,
        reason: InterruptedReason,
    ) -> (StopOutcome, PendingSettlement) {
        let Some(project_dir) = self.projects.get(slug).cloned() else {
            return (StopOutcome::default(), PendingSettlement::nothing());
        };
        let mut record_error: Option<String> = None;
        let interrupted = cut.map(|cut| {
            let row_turn_id = format!("interrupted:{}", cut.exec_turn_id);
            let (narration, text) = match cut.partial.as_ref() {
                // The vendor could not be asked: say the narration is UNKNOWN
                // rather than write an empty `assistant` that reads as silence.
                None => (InterruptedNarration::Unknown, String::new()),
                Some(partial) if partial.text.trim().is_empty() => {
                    (InterruptedNarration::Empty, String::new())
                }
                Some(partial) => (InterruptedNarration::Recorded, partial.text.clone()),
            };
            let truncated = cut.partial.as_ref().is_some_and(|p| p.truncated());
            let record = patele_harness::execution::turns_mirror::TurnRecord {
                exec_turn_id: Some(cut.exec_turn_id.clone()),
                turn_id: row_turn_id.clone(),
                ts: chrono::Utc::now(),
                vendor: vendor_str(vendor).to_string(),
                role: role.to_string(),
                user: String::new(),
                assistant: text,
                usage: serde_json::Value::Null,
                status: None,
                tool_calls: Vec::new(),
                attachments: Vec::new(),
                // The one word every reader branches on. A row carrying
                // `interrupted` is NOT a completion: the restart reconcile
                // refuses to build a notification from it, and `agent_read`
                // shows it as what it is.
                outcome: Some(INTERRUPTED_OUTCOME.to_string()),
                error_kind: Some(reason.as_str().to_string()),
                error: Some(interrupted_note(sid, narration, truncated)),
                conclusion: None,
                continues_exec_turn: None,
            };
            if let Err(error) =
                patele_harness::execution::turns_mirror::append_turn(&project_dir, sid, &record)
            {
                // The transcript row IS the record of what was cut; losing it
                // silently is how a stopped session came to read back as having
                // said nothing. Report it, never swallow it (issue #197 E).
                tracing::warn!(session = %sid, %error,
                    "patele-im: failed to record the turn a stop cut short");
                record_error = Some(format!("interrupted record not written: {error:#}"));
            }
            InterruptedTurn {
                reason,
                exec_turn_id: cut.exec_turn_id,
                row_turn_id,
                narration,
                request_ids: Vec::new(),
            }
        });
        let (mut outcome, settlement) =
            self.settle_stopped_requests(sid, &project_dir, interrupted);
        if let Some(error) = record_error {
            outcome.note_settle_error(error);
        }
        (outcome, settlement)
    }

    /// Give every request the stopped child still owed its final reading.
    ///
    /// Four fates, and they are different things to tell a dispatcher: bound to
    /// the turn that was cut (`interrupted`), still held in a queue file that
    /// names it and due to replay (left outstanding), written to a harness that
    /// is now gone (`interrupted` — delivery was never confirmed and never will
    /// be), or confirmed never handed over (`undelivered`).
    ///
    /// Retention is only ever claimed where it can be PROVED: the parked-input
    /// mirror carries execution-turn ids and the pending queue carries request
    /// ids, so a row that names neither is counted as `retained_unattributed`
    /// and attributed to nobody.
    fn settle_stopped_requests(
        &mut self,
        sid: &str,
        project_dir: &Path,
        mut interrupted: Option<InterruptedTurn>,
    ) -> (StopOutcome, PendingSettlement) {
        use patele_harness::RequestState;
        let held = self.retained_lines(project_dir, sid);
        let cut_turn = interrupted.as_ref().map(|i| i.exec_turn_id.clone());
        let mut outcome = StopOutcome {
            retained_unattributed: held.pending.unattributed,
            ..StopOutcome::default()
        };
        let Some(mirror) = self.delegations.get_mut(sid) else {
            outcome.interrupted = interrupted;
            return (outcome, PendingSettlement::nothing());
        };
        for request in mirror.store.requests.iter_mut() {
            if request.state.is_terminal() {
                continue;
            }
            let turn = request.turn_id.clone().unwrap_or_default();
            if !turn.is_empty() && cut_turn.as_deref() == Some(turn.as_str()) {
                request.state = RequestState::Interrupted;
                request.queue_position = None;
                if let Some(i) = interrupted.as_mut() {
                    i.request_ids.push(request.request_id.clone());
                }
                continue;
            }
            let retained_in = held.holding(request);
            let delivery = delivery_word(request, &held);
            if retained_in.is_none() {
                // Nothing holds it and nothing will run it: it is over. Which
                // way it ended is exactly the `delivery` claim — patele never
                // handed it over, or the bytes went out unwitnessed.
                request.state = if delivery == DELIVERY_UNDELIVERED {
                    RequestState::Undelivered
                } else {
                    RequestState::Interrupted
                };
                request.queue_position = None;
            }
            outcome.undelivered.push(UndeliveredRequest {
                request_id: request.request_id.clone(),
                title: request.title.clone(),
                state: request.state.as_str(),
                delivery,
                retained_in,
            });
        }
        outcome.interrupted = interrupted;
        let settlement = PendingSettlement {
            write: Some((
                sid.to_string(),
                mirror.project_dir.clone(),
                mirror.store.clone(),
            )),
        };
        (outcome, settlement)
    }

    /// [`Self::stop_session`] for a sid patele holds no process for. Nothing to
    /// close — the whole job is to make the decision durable so no resume path
    /// brings it back.
    fn stop_released_session(&mut self, sid: &str) -> Result<()> {
        let (slug, _cwd, meta) = self
            .find_meta_for_sid(sid)
            .map_err(|_| anyhow!("unknown session: {sid}"))?;
        if !meta.managed_by.is_driveable() {
            return Err(anyhow!(
                "session {sid} is a hand-started agent that enrolled with patele (external); \
                 patele holds no thread for it and cannot stop it"
            ));
        }
        let already_stopped = meta.stopped_at.is_some();
        self.principals.forget(sid);
        // A rebuild already spawning this sid off the lock (the watcher's, or
        // an on-demand resume) must not install it after the stop: without
        // its reservation, `apply_rebuilt_session` discards the thread.
        self.rebuild_reservations.remove(sid);
        if let Ok(mut map) = self.body_ends.lock() {
            map.remove(sid);
        }
        self.current_session.retain_values(|v| v != sid);
        self.record_explicit_stop(sid);
        if !already_stopped {
            self.emit_session_lifecycle(sid, &slug, "stopped", "user");
        }
        self.persist_routing()?;
        Ok(())
    }

    /// Record an explicit stop in `meta.json` (through the catalog, so the
    /// in-memory index stays in lockstep with disk). Best-effort and
    /// idempotent — the first stop's timestamp stands.
    fn record_explicit_stop(&self, sid: &str) {
        let Some(entry) = self.session_catalog.find_or_load(sid, &self.projects) else {
            return;
        };
        if entry.meta.stopped_at.is_some() {
            return;
        }
        let mut meta = entry.meta;
        meta.stopped_at = Some(chrono::Utc::now().to_rfc3339());
        if let Err(error) = self.session_catalog.write(&entry.project_dir, &meta) {
            tracing::warn!(%sid, %error, "patele-im: failed to record session stop in meta.json");
        }
    }

    /// Clear the explicit-stop marker: the user is driving this session again,
    /// so it is no longer stopped. Called from the ONE rebuild apply point
    /// every resume path funnels through.
    fn clear_explicit_stop(&self, sid: &str) {
        let Some(entry) = self.session_catalog.find_or_load(sid, &self.projects) else {
            return;
        };
        if entry.meta.stopped_at.is_none() {
            return;
        }
        let mut meta = entry.meta;
        meta.stopped_at = None;
        if let Err(error) = self.session_catalog.write(&entry.project_dir, &meta) {
            tracing::warn!(%sid, %error, "patele-im: failed to clear session stop in meta.json");
        }
    }

    /// Interrupt a session's CURRENTLY-RUNNING turn without destroying it (the
    /// non-destructive twin of [`Self::stop_session`]). Looks up the session,
    /// calls the owning adapter's `interrupt_turn` (stream-json `interrupt`
    /// control_request / TUI ESC / legacy harness `turn/interrupt`) — an OUT-OF-BAND
    /// control that reaches the vendor mid-turn — and returns. The session is
    /// left fully live + idle: NO pump abort, NO `close_thread`, NO map
    /// removal, NO `current_session` change, NO persist (nothing changed in the
    /// registry), so a following `/model` etc. drives the SAME session on the
    /// SAME context.
    ///
    /// This is the ACL-less core shared by the IM `/interrupt` command (which
    /// applies `chat_can_access` first) and the web `POST
    /// /sessions/{sid}/interrupt` route (which applies the project ACL via
    /// `gate_sid` first). Unknown sid → `Err` so the web edge can 404.
    ///
    /// A DETACHED sid (its body outlived the previous daemon) has no control
    /// channel left to interrupt through, so the interrupt ends that body
    /// instead and the session comes back by sid — see
    /// `Self::end_detached_body`.
    pub async fn interrupt_session(&mut self, sid: &str) -> Result<()> {
        if self.end_detached_body(sid) {
            return Ok(());
        }
        let session = self
            .sessions
            .get(sid)
            .ok_or_else(|| anyhow!("unknown session: {sid}"))?;
        let thread = session.thread.clone();
        let adapter = Arc::clone(&session.adapter);
        adapter
            .interrupt_turn(&thread)
            .await
            .map_err(|e| anyhow!("interrupt failed for {sid}: {e}"))?;
        Ok(())
    }

    /// Rename a session's user-facing title — the ACL-less core every frontend
    /// shares (IM `/rename`, web `PATCH /api/v1/sessions/{sid}`), so the two
    /// can never diverge in what a rename means.
    ///
    /// Three things happen, in this order:
    ///
    /// 1. **patele SoT** — the cleaned title (the same rule-based
    ///    [`truncate_title`] the auto-title path uses; no LLM, ever) lands in
    ///    `meta.json` as `TitleSource::User`, which `apply_title` treats as
    ///    STICKY (never overwritten later by the first-message auto-title or a
    ///    vendor `ai-title`).
    /// 2. **vendor mirror** — the same title is pushed to the vendor's OWN
    ///    title surface via [`HarnessAdapter::set_session_title`], so the
    ///    session reads identically in `pi --resume`'s picker / legacy harness's
    ///    thread list. Best-effort by design: the vendor answer is REPORTED
    ///    ([`TitleSync`]), never fatal — meta.json is the SoT and the user's
    ///    rename must not fail because a vendor has no title API.
    /// 3. **live surfaces** — a `SessionLifecycle{state:"renamed"}` broadcast,
    ///    the same frame capacity eviction uses, so every open web console
    ///    refreshes its rail the moment an IM `/rename` lands (and vice versa).
    ///
    /// Works on a LIVE **or a STOPPED** session: `meta.json` outlives the live
    /// map, so the sid is resolved from the live map first and from the
    /// on-disk metas otherwise (the same ladder [`Self::project_slug_for_sid`]
    /// walks). A stopped session simply has no live thread to hand the vendor
    /// push, which the adapter reports as [`TitleSync::Deferred`].
    pub async fn rename_session(&self, sid: &str, raw_title: &str) -> Result<SessionRename> {
        let cleaned =
            truncate_title(raw_title).ok_or_else(|| anyhow!("title must not be blank"))?;
        // Resolve (project dir, vendor, adapter, live thread) for a live OR a
        // stopped session. A stopped one has no adapter instance in the live
        // map, so mint one from the same factory every spawn path uses — it is
        // a plain value (no child process) until something spawns through it.
        let (dir, vendor, adapter, thread) = match self.sessions.get(sid) {
            Some(session) => {
                let dir = self
                    .projects
                    .get(&session.project)
                    .cloned()
                    .ok_or_else(|| anyhow!("unknown project: {}", session.project))?;
                (
                    dir,
                    session.vendor,
                    Arc::clone(&session.adapter),
                    Some(session.thread.clone()),
                )
            }
            None => {
                let (_slug, dir, meta) = self.find_meta_for_sid(sid)?;
                let adapter = (self.adapter_factory)(meta.vendor, meta.protocol);
                (dir, meta.vendor, adapter, None)
            }
        };

        let mut meta = self
            .session_catalog
            .find_or_load(sid, &self.projects)
            .map(|entry| entry.meta)
            .ok_or_else(|| anyhow!("meta.json missing for session {sid}"))?;
        let previous = meta.title.clone();
        apply_title(&mut meta, cleaned.clone(), TitleSource::User);
        self.persist_session_meta(&dir, &meta)?;

        let target = SessionTitleTarget {
            sid: sid.to_string(),
            vendor_uuid: meta.vendor_uuid.clone(),
            project_dir: dir,
            thread,
        };
        let vendor_sync = match adapter.set_session_title(&target, &cleaned).await {
            Ok(sync) => sync,
            Err(err) => {
                // The patele-side rename already succeeded; say what the vendor
                // did rather than failing a rename the user can see took.
                tracing::warn!(%sid, %err, "patele-im: vendor title push failed");
                TitleSync::Deferred(format!("vendor push failed: {err}"))
            }
        };

        self.emit_session_renamed(sid, &meta.slug);
        Ok(SessionRename {
            sid: sid.to_string(),
            title: cleaned,
            previous,
            vendor: vendor_str(vendor).to_string(),
            vendor_sync,
        })
    }

    /// Broadcast-only twin of a rename for live web surfaces (the durable state
    /// twin is `meta.json` itself, already written by the caller). Same frame
    /// family as [`Self::emit_session_evicted`], so the SPA's existing
    /// `session_lifecycle` listener refreshes the rail with no client change.
    fn emit_session_renamed(&self, sid: &str, slug: &str) {
        self.emit_user_signal(GatewayEvent {
            interim: false,
            id: format!("session-renamed-{sid}"),
            channel: String::new(),
            chat_id: String::new(),
            thread_ts: None,
            content: format!("session renamed: {sid}"),
            kind: GatewayEventKind::SessionLifecycle {
                state: "renamed".to_string(),
                reason: "user".to_string(),
            },
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: Some(slug.to_string()),
        });
    }
}

/// Stringify a vendor for the [`SessionView`] wire shape. Kept local so
/// the web layer never depends on the harness enum's serde rename.
fn vendor_str(v: AgentVendor) -> &'static str {
    match v {
        AgentVendor::Pi => "pi",
    }
}

/// Project one external ledger node into the shared [`SessionView`] shape, so
/// a hand-started client reads as the session it is on every surface that lists
/// sessions.
///
/// Everything comes from its `meta.json` (the one ledger shape), and whatever
/// patele cannot observe is left absent rather than invented: no cost/token
/// fabrication, no role (nothing was projected onto this
/// process), and `status` is never `working` — the only liveness patele has is
/// when the client last spoke to `/mcp`, mirrored into `last_active`, so the row
/// says `idle` and puts the honest silence in `last_activity_seconds`.
/// The row a detached body contributes to [`Gateway::session_views`]:
/// `status: "detached"`, `driveable: false`, the body facts in `detached`.
fn detached_body_view(
    d: &DetachedBody,
    meta: Option<&SessionMeta>,
    current: &std::collections::HashSet<String>,
) -> SessionView {
    let m = |f: &dyn Fn(&SessionMeta) -> String| meta.map(f).unwrap_or_default();
    SessionView {
        sid: d.sid.clone(),
        project: d.slug.clone(),
        role: m(&|m| m.role.clone()),
        vendor: meta
            .map(|m| vendor_str(m.vendor).to_string())
            .unwrap_or_default(),
        permission_mode: meta
            .map(|m| m.permission_mode.as_str().to_string())
            .unwrap_or_default(),
        protocol: meta
            .map(|m| m.protocol.as_str().to_string())
            .unwrap_or_default(),
        host: meta
            .map(|m| {
                if m.host.is_empty() {
                    "local".to_string()
                } else {
                    m.host.clone()
                }
            })
            .unwrap_or_else(|| "local".to_string()),
        current: current.contains(&d.sid),
        status: "detached".to_string(),
        residency: RESIDENCY_DETACHED.to_string(),
        last_activity_seconds: None,
        created_at: m(&|m| m.created_at.clone()),
        last_active: m(&|m| m.last_active.clone()),
        title: meta.and_then(|m| m.title.clone()),
        turn_count: meta.map(|m| m.turn_count).unwrap_or(0),
        cost_usd: meta.and_then(|m| m.cost_usd),
        tokens_total: meta.and_then(|m| m.tokens_total),
        model: meta.and_then(|m| m.model.clone().or_else(|| m.observed_model.clone())),
        parent_sid: meta.and_then(|m| m.parent_sid.clone()),
        delegation_depth: meta.map(|m| m.delegation_depth).unwrap_or(0),
        driveable: false,
        detached: Some(d.view()),
        // Filled in by whoever pays the per-row transcript tail read.
        context_pct: None,
    }
}

/// `anyhow` downcast for the body gate's typed refusal.
fn is_body_detached_error(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<GatewayRequestError>(),
        Some(GatewayRequestError::SessionBodyDetached { .. })
    )
}

/// Cap on the rows one IM `/sessions` message prints. Now that a listing
/// spans resident ∪ released sessions, a long-lived project's full history
/// would otherwise arrive as a wall of text on a phone; the truncated count is
/// reported in the footer and `/use <id>` still reaches any of them.
const IM_SESSIONS_MAX_ROWS: usize = 15;

/// One row of the IM `/sessions` listing, from whichever side of the residency
/// axis it came. Lets the renderer treat both alike for ordering, tree
/// building and formatting while keeping their DATA sources distinct — a
/// resident row asks its adapter, a released row reads what was persisted.
enum SessionRowSource<'a> {
    Resident(&'a GatewaySession),
    Released(&'a str, &'a SessionMeta),
}

impl SessionRowSource<'_> {
    fn sid(&self) -> &str {
        match self {
            SessionRowSource::Resident(s) => &s.id,
            SessionRowSource::Released(_, meta) => &meta.sid,
        }
    }

    fn vendor(&self) -> &'static str {
        match self {
            SessionRowSource::Resident(s) => vendor_str(s.vendor),
            SessionRowSource::Released(_, meta) => vendor_str(meta.vendor),
        }
    }

    fn host(&self) -> &str {
        match self {
            SessionRowSource::Resident(s) => &s.host,
            SessionRowSource::Released(_, meta) => &meta.host,
        }
    }

    fn parent_sid(&self) -> Option<&str> {
        match self {
            SessionRowSource::Resident(s) => s.parent_sid.as_deref(),
            SessionRowSource::Released(_, meta) => meta.parent_sid.as_deref(),
        }
    }

    fn role(&self) -> &str {
        match self {
            SessionRowSource::Resident(s) => &s.role,
            SessionRowSource::Released(_, meta) => &meta.role,
        }
    }

    /// Project slug. `fallback` covers a resident session whose project the
    /// caller could not name (never happens in practice — the live map carries
    /// it — but the web row shape has four mandatory fields).
    fn slug_of<'a>(&'a self, fallback: &'a str) -> &'a str {
        match self {
            SessionRowSource::Resident(s) => {
                if s.project.is_empty() {
                    fallback
                } else {
                    &s.project
                }
            }
            SessionRowSource::Released(slug, _) => slug,
        }
    }

    fn is_released(&self) -> bool {
        matches!(self, SessionRowSource::Released(..))
    }

    /// The harness as an [`AgentVendor`] — for per-vendor decisions such as
    /// which fleet session may lend its account usage to the `/status` card.
    /// [`Self::vendor`] is the display form.
    fn vendor_kind(&self) -> AgentVendor {
        match self {
            SessionRowSource::Resident(s) => s.vendor,
            SessionRowSource::Released(_, meta) => meta.vendor,
        }
    }

    /// The real vendor `--resume` id: off the live thread for a resident
    /// session (the cell both the spawn and resume paths populate), off
    /// `meta.json` for a released one. `None` — never a fabricated id — for a
    /// tmux / the legacy harness session that carries no stream-json uuid.
    fn vendor_uuid(&self) -> Option<String> {
        match self {
            SessionRowSource::Resident(s) => thread_vendor_uuid(&s.thread),
            SessionRowSource::Released(_, meta) => {
                Some(meta.vendor_uuid.clone()).filter(|uuid| !uuid.is_empty())
            }
        }
    }
}

/// A session's `@handle` from its durable record — the same rule
/// `plan_session_rebuild` applies when it puts one back in the live map
/// (roleless ⇒ the sid, so addressing stays unique and non-empty).
fn meta_handle(meta: &SessionMeta) -> &str {
    if meta.role.is_empty() {
        &meta.sid
    } else {
        &meta.role
    }
}

/// Residency as the DURABLE record alone can tell it (no live map): a
/// hand-started node, an explicitly stopped session, or a released one.
fn residency_of_meta(meta: &SessionMeta) -> &'static str {
    if !meta.managed_by.is_driveable() {
        RESIDENCY_EXTERNAL
    } else if meta.stopped_at.is_some() {
        RESIDENCY_STOPPED
    } else {
        RESIDENCY_RELEASED
    }
}

/// The row a RELEASED session contributes to a listing — everything from
/// `meta.json`, nothing invented. `status` starts at `"idle"` and is replaced
/// by the caller's activity resolver (the file verdict), the same treatment a
/// resident row's `"live"` placeholder gets.
fn released_session_view(
    meta: &SessionMeta,
    slug: &str,
    current: &std::collections::HashSet<String>,
) -> SessionView {
    SessionView {
        sid: meta.sid.clone(),
        project: slug.to_string(),
        role: meta.role.clone(),
        vendor: vendor_str(meta.vendor).to_string(),
        permission_mode: meta.permission_mode.as_str().to_string(),
        protocol: meta.protocol.as_str().to_string(),
        host: if meta.host.is_empty() {
            "local".to_string()
        } else {
            meta.host.clone()
        },
        current: current.contains(&meta.sid),
        status: "idle".to_string(),
        residency: RESIDENCY_RELEASED.to_string(),
        last_activity_seconds: None,
        created_at: meta.created_at.clone(),
        last_active: meta.last_active.clone(),
        title: meta.title.clone(),
        turn_count: meta.turn_count,
        cost_usd: meta.cost_usd,
        tokens_total: meta.tokens_total,
        model: meta.model.clone().or_else(|| meta.observed_model.clone()),
        parent_sid: meta.parent_sid.clone(),
        delegation_depth: meta.delegation_depth,
        // Sending it work resumes it by sid — that IS the contract.
        driveable: true,
        detached: None,
        // Filled in by whoever pays the per-row transcript tail read.
        context_pct: None,
    }
}

fn external_node_view(meta: &SessionMeta) -> SessionView {
    let silent_seconds = chrono::DateTime::parse_from_rfc3339(&meta.last_active)
        .ok()
        .map(|ts| {
            (chrono::Utc::now() - ts.with_timezone(&chrono::Utc))
                .num_seconds()
                .max(0) as u64
        });
    SessionView {
        sid: meta.sid.clone(),
        project: meta.slug.clone(),
        role: String::new(),
        vendor: vendor_str(meta.vendor).to_string(),
        permission_mode: meta.permission_mode.as_str().to_string(),
        protocol: meta.protocol.as_str().to_string(),
        host: if meta.host.is_empty() {
            "local".to_string()
        } else {
            meta.host.clone()
        },
        // `current` means "the focused session of some routed chat"; patele
        // routes no chat to a client it cannot submit a turn to.
        current: false,
        status: "idle".to_string(),
        residency: RESIDENCY_EXTERNAL.to_string(),
        last_activity_seconds: silent_seconds,
        created_at: meta.created_at.clone(),
        last_active: meta.last_active.clone(),
        title: meta.title.clone(),
        turn_count: meta.turn_count,
        cost_usd: meta.cost_usd,
        tokens_total: meta.tokens_total,
        model: meta.model.clone(),
        parent_sid: meta.parent_sid.clone(),
        delegation_depth: meta.delegation_depth,
        driveable: false,
        detached: None,
        // Filled in by whoever pays the per-row transcript tail read.
        context_pct: None,
    }
}

/// Model ids commonly repeat the vendor name as their own prefix
/// (`claude-opus-4-8`, `acp-4.5`) — since the compact `/sessions` row
/// ALREADY leads with the vendor (`sid vendor.model…`), showing the model
/// verbatim reads redundant: `pi.claude-opus-4-8[1m]`. This strips a
/// leading `{vendor}` + separator (`-`/`_`/`.`/`/`) for DISPLAY ONLY —
/// `pi.opus-4-8[1m]` — never touching the real model id used for
/// `--model` respawns / cost accounting / persistence. A false-positive
/// partial-word match (no separator boundary) or a match that would leave
/// nothing after stripping returns `model` unchanged.
fn strip_vendor_prefix<'a>(vendor: &str, model: &'a str) -> &'a str {
    let lower = model.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix(vendor) else {
        return model;
    };
    let sep_len = match rest.as_bytes().first() {
        None => 0,
        Some(b'-' | b'_' | b'.' | b'/') => 1,
        Some(_) => return model,
    };
    let stripped = &model[vendor.len() + sep_len..];
    if stripped.is_empty() {
        model
    } else {
        stripped
    }
}

fn activity_marker(activity: &str) -> &'static str {
    match activity {
        "working" => "🟡 working",
        "idle" => "🟢 idle",
        "stale" => "🟠 stale",
        "stuck" => "🔴 stuck",
        _ => "⚪ unknown",
    }
}

/// Split a `/rename` argument into an explicit `[<sid>] <title>` pair. A
/// leading `s<N>` token counts as a TARGET only when a title follows it, so
/// `/rename s3` still titles the current session `s3` rather than trying to
/// rename `s3` to nothing. Pure — unit-tested directly.
fn split_leading_sid(rest: &str) -> Option<(&str, &str)> {
    let (head, tail) = rest.split_once(char::is_whitespace)?;
    let looks_like_sid = head
        .strip_prefix('s')
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    let title = tail.trim();
    (looks_like_sid && !title.is_empty()).then_some((head, title))
}

/// The `/rename` receipt: which session changed, from what to what, and how
/// far the new title travelled. The vendor clause is NEVER omitted — a title
/// that only exists patele-side must not read as though the vendor adopted it.
fn render_rename_receipt(r: &SessionRename) -> String {
    let mut out = match r.previous.as_deref().filter(|p| !p.is_empty()) {
        Some(prev) => format!("已重命名 {} 「{prev}」→「{}」", r.sid, r.title),
        None => format!("已重命名 {} →「{}」", r.sid, r.title),
    };
    out.push('\n');
    out.push_str(&match &r.vendor_sync {
        TitleSync::Pushed => format!("· 已同步到 {} 自己的会话标题", r.vendor),
        TitleSync::Deferred(reason) => format!("· 仅 patele 侧({reason})"),
        TitleSync::Unsupported => format!("· 仅 patele 侧({} 无会话标题接口)", r.vendor),
    });
    out
}

/// v0.8.22 P1 — one read-modify-write refreshing meta.json's activity trio
/// when paneless work starts or an assistant/error row lands: `last_active`
/// (as `touch_last_active` always did), `turn_count` (vendor turn ordinal from
/// user rows), and `cost_usd` (this sid's priced `chat_turn_completed` events in
/// progress.jsonl — the same
/// deterministic per-turn accounting `GET /api/v1/status`'s
/// `build_session_cost_rows` uses, scoped to one sid). Best-effort, like the
/// `touch_last_active` it replaces: a missing/unreadable meta is silently
/// skipped, never blocking the reply. Called from the detached event pump
/// (free function, not a `&self` method — the pump has already moved its
/// captures out of the gateway by the time this runs).
fn refresh_session_activity_meta(
    project_dir: &Path,
    slug: &str,
    sid: &str,
    vendor: AgentVendor,
    projection: Option<&crate::progress_projection::ProgressProjection>,
    catalog: &crate::session_catalog::SessionCatalog,
) {
    let Some(mut meta) = catalog.get(sid).map(|entry| entry.meta) else {
        return;
    };
    meta.last_active = chrono::Utc::now().to_rfc3339();
    // An unreadable mirror keeps the stored count rather than writing 0.
    if let Some(digest) = patele_harness::execution::turns_mirror::digest(project_dir, sid) {
        meta.turn_count = digest.user_turns;
    }
    if let Some(session) = projection.and_then(|projection| projection.session_snapshot(slug, sid))
    {
        meta.cost_usd = session.pricing(vendor).cost_usd;
        meta.tokens_total = session.tokens_total;
        if session.observed_model.is_some() {
            meta.observed_model = session.observed_model;
        }
    }
    let _ = catalog.write(project_dir, &meta);
}

/// Admin-web fallback for an unowned legacy resource or an unknown sid.
/// The error a submit returns when the session it targets could not be
/// brought back: what failed, that THIS message was not delivered (so sending
/// it again is safe), and the way out when retrying keeps failing. The cause
/// stays downcastable for typed callers.
fn undelivered_after_resume_failure(sid: &str, err: anyhow::Error) -> anyhow::Error {
    let advice = format!(
        "{sid} could not be resumed: {err:#}. This message was not delivered — send it again \
         to retry; if it keeps failing, `/new` starts a fresh session."
    );
    err.context(advice)
}

/// How a recovered answer says the unobserved turn came to an end, by the
/// reason its body's exit was recorded under.
fn unobserved_end_phrase(reason: &str) -> &'static str {
    match reason {
        "interrupted" => "was working while patele restarted, until /interrupt ended that process",
        "ended_idle" | "ended_stalled" => {
            "was working while patele restarted, until a waiting message ended that process"
        }
        _ => "finished this turn while patele was restarting",
    }
}

fn web_api_chat() -> ChatKey {
    ChatKey::new("web", "web-api", "web-api")
}

/// v0.8.20 — the canonical OWNER identity of a frontend chat (web↔IM
/// convergence). A per-tenant IM bot (`"<platform>@<tenant>"`) and that tenant's
/// web console are ONE identity (`user:<tenant>`), so both frontends OWN + SEE
/// the same sessions. Everything else (the admin/global bot) owns by the chat
/// itself. The `user:` namespace is a SYNTHETIC identity channel — it is NEVER a
/// delivery channel; reply routing uses the per-turn `reply_to` (the actual
/// frontend chat, e.g. the web console's channel `"web"`), NOT the owner (see
/// `pump_target`). So the owner tag stays clear (`user:<id>`) while web SSE / IM
/// delivery is untouched.
///
/// Never carries a thread: ownership is per CONVERSATION, so a session created
/// in one thread is owned — and reachable — from every thread of it.
fn canonical_owner(chat: &ChatKey) -> ChatKey {
    if let Some(tid) = crate::transport::tenant_of_bot_channel(&chat.channel) {
        // A per-tenant IM bot → its tenant identity.
        ChatKey::new("user", tid, tid)
    } else if chat.channel == "web" {
        // The web console (admin `web-api` or a tenant) → the user identity. The
        // frontend chat itself (channel "web") remains the delivery `reply_to`.
        ChatKey::new("user", &chat.chat_id, &chat.chat_id)
    } else {
        // The admin/global IM bot, etc. — owns by the chat itself (its
        // conversation, not one of its threads).
        chat.conversation()
    }
}

/// Map a canonical resource owner back to a concrete delivery frontend.
/// Synthetic `user:<id>` identities use that user's web channel; real IM
/// owners already name their delivery channel directly.
fn reply_target_for_owner(owner: &ChatKey) -> ChatKey {
    if owner.channel == "user" {
        ChatKey::new("web", &owner.chat_id, &owner.chat_id)
    } else {
        owner.clone()
    }
}

/// Reconcile live `patele-chat-*` process names against a set of *tracked*
/// canonical session names. A live name present in `tracked_names` is
/// `tracked`; any other (parseable) live name is an `orphan` — a process that
/// outlived the daemon that spawned it. Matching is by the *computed* canonical
/// name, so dash-containing slugs stay unambiguous; the live name is only
/// parsed to describe an orphan for display.
///
/// This is the daemon-independent core behind [`Gateway::reconcile_chat_sessions`].
/// The read-only `patele sessions` CLI view calls it directly, passing tracked
/// names loaded from the persisted registry via [`tracked_chat_session_names`].
pub fn reconcile_chat_sessions(
    tracked_names: &std::collections::BTreeSet<String>,
    live_chat_names: &[String],
) -> SessionInventory {
    let mut inventory = SessionInventory::default();
    for name in live_chat_names {
        if tracked_names.contains(name) {
            inventory.tracked.push(name.clone());
        } else if let Some((slug, sid)) = parse_chat_session_name(name) {
            // v0.8.8 F1 — `parse_chat_session_name` now yields (slug, sid).
            inventory.orphans.push(OrphanSession {
                name: name.clone(),
                slug,
                sid,
            });
        }
    }
    inventory.tracked.sort();
    inventory.tracked.dedup();
    inventory.orphans.sort_by(|a, b| a.name.cmp(&b.name));
    inventory
}

/// v0.8.21 Wave-2 — the session `meta.json`s that were LIVE at last persist,
/// resolved from `routing.json.live_sids` (the live-set) ⋈ each session's
/// `meta.json` (the SoT). The daemon-independent source the `patele session ls`
/// / `status` views reconcile against — replaces parsing the retired
/// `gateway-state.json` `sessions` vec. STOPPED sessions (whose meta.json
/// lingers as history) are excluded because they are not in `live_sids`.
///
/// Returns empty when routing.json is absent / unreadable / lists no live sids,
/// or when config.yaml can't be loaded — every case means "nothing to reconcile
/// against", never an error (these are glance views, not liveness gates).
fn live_session_metas(patele_root: &Path) -> Vec<SessionMeta> {
    let routing_path = crate::routing_state_path_in(patele_root);
    let Ok(raw) = std::fs::read_to_string(&routing_path) else {
        return vec![];
    };
    let Ok(routing) = serde_json::from_str::<RoutingState>(&raw) else {
        return vec![];
    };
    let live: HashSet<String> = routing.live_sids.into_iter().collect();
    if live.is_empty() {
        return vec![];
    }
    let Ok(cfg) = patele_core::config::load(patele_root) else {
        return vec![];
    };
    let mut out = vec![];
    for project in cfg.projects {
        for meta in list_session_metas(&project.path) {
            if live.contains(&meta.sid) {
                out.push(meta);
            }
        }
    }
    out
}

/// Load the set of canonical chat-session names (`patele-chat-<slug>-<sid>`)
/// the gateway has live, from `routing.json` + the live sessions' `meta.json`
/// (v0.8.21 Wave-2; see `live_session_metas`).
///
/// Returns an empty set when nothing is persisted yet — so every live OS pane
/// is by definition an orphan. The daemon-independent registry source the
/// `patele sessions` CLI view reconciles against; strictly read-only.
pub fn tracked_chat_session_names(
    patele_root: &Path,
) -> Result<std::collections::BTreeSet<String>> {
    Ok(live_session_metas(patele_root)
        .into_iter()
        // v0.8.8 F1 — canonical name keys on the sid (`s<N>`), matching the
        // pane name the adapter spawns; computing from role here would make
        // every live pane reconcile as an orphan.
        .map(|m| chat_session_name(&m.slug, &m.sid))
        .collect())
}

/// v0.8.8 B4/F3 — one tracked gateway session, flattened for out-of-process
/// readers (the `patele session ls` / `patele status` CLI). The gateway's
/// in-memory [`SessionView`] lives inside the daemon process; the CLI is a
/// separate process and reads the persisted `routing.json` + `meta.json` (the
/// v0.8.21 Wave-2 SoT). This projection exposes exactly the columns those views
/// render (sid · project · role · vendor · permission_mode).
#[derive(Debug, Clone)]
pub struct TrackedSessionRow {
    /// Gateway session id (`s<N>`) — the unique session key (F1).
    pub sid: String,
    /// Project slug the session runs in.
    pub project: String,
    /// Agent role (display label).
    pub role: String,
    /// Vendor, stringified (`"pi"`).
    pub vendor: String,
    /// Permission posture wire string (`"skip"` / `"hitl"`).
    pub permission_mode: String,
    /// RFC3339 `last_active` from `meta.json` (v0.8.22 P0-3), used to sort
    /// `patele session ls` by recency instead of sid string order.
    pub last_active: String,
    /// v0.8.22 P1 — user-facing session title from `meta.json`. `None` when
    /// not yet titled — `patele session ls` falls back to role/sid display.
    pub title: Option<String>,
}

/// Load the gateway's live sessions as flat [`TrackedSessionRow`]s from
/// `routing.json` + each live session's `meta.json` (v0.8.21 Wave-2; see
/// `live_session_metas`).
///
/// Shares the exact read path of [`tracked_chat_session_names`] so the two
/// daemon-independent CLI views (`session ls` reconcile + `status` nesting)
/// never drift. **Nothing persisted ⇒ empty `Vec`**, never an error. The
/// sub-second drift between the in-memory gateway map and this on-disk snapshot
/// is accepted for the status / ls views (a glance, not a liveness gate).
pub fn tracked_chat_sessions(patele_root: &Path) -> Result<Vec<TrackedSessionRow>> {
    Ok(live_session_metas(patele_root)
        .into_iter()
        .map(|m| TrackedSessionRow {
            sid: m.sid,
            project: m.slug,
            role: m.role,
            vendor: vendor_str(m.vendor).to_string(),
            permission_mode: m.permission_mode.as_str().to_string(),
            last_active: m.last_active,
            title: m.title,
        })
        .collect())
}

impl Gateway {
    /// Abort every per-session event pump.
    ///
    /// [`Drop`] calls this too, but relying on Drop alone is fragile: the
    /// gateway lives behind an `Arc<Mutex<Gateway>>` whose clones (the restore
    /// / notifier tasks, the web `AppState`, the MCP socket server) can outlive
    /// the daemon future, so the Drop may never run at shutdown. The pumps are
    /// then merely *detached* — a dropped `JoinHandle` does NOT cancel its task
    /// — and keep polling their adapters forever. Harmless when the process
    /// exits, but a real leak in-process: a second daemon started in the same
    /// process races the stale pumps for the same session's events, and
    /// whichever pops first wins. So the daemon shutdown path calls this
    /// explicitly, alongside the listener/consumer aborts.
    pub fn abort_event_pumps(&mut self) {
        for (_, handle) in std::mem::take(&mut self.event_pumps) {
            handle.abort();
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.abort_event_pumps();
    }
}

/// How long the pump waits before rebuilding a detached inbound attachment:
/// 250ms, 500ms, 1s … capped at 60s. The first wait is short because the
/// common case (a shared connection swapped out under an idle session) heals
/// in milliseconds, and the blind window is exactly the cost. Capping rather
/// than giving up is the other half: a session outlives any single transport,
/// so while the session is live the pump keeps offering to re-attach, and a
/// vendor that comes back after an outage becomes observable again without the
/// user doing anything.
fn reattach_backoff(attempts: u32) -> std::time::Duration {
    const BASE_MS: u64 = 250;
    const CEILING: std::time::Duration = std::time::Duration::from_secs(60);
    std::time::Duration::from_millis(BASE_MS.saturating_mul(1u64 << attempts.min(10))).min(CEILING)
}

/// The one message a turn gets when its transport disappeared underneath it.
/// Deliberately routed through the ordinary vendor-failure path (see the
/// pump's stream-end arm), so a swallowed turn produces the same ledger row,
/// `turns.jsonl` record and parent notification a vendor-reported failure
/// would — 兜底不写进账本、不通知父会话,就等于没有兜底.
fn detached_turn_message(turn_id: &str) -> String {
    let turn = if turn_id.is_empty() {
        String::new()
    } else {
        format!(" {turn_id}")
    };
    format!(
        "⚠️ The inbound event stream dropped while turn{turn} was running — the transport \
         carrying it was replaced or its child exited, so this turn can no longer be observed \
         and is recorded as failed. patele re-attaches automatically (its side effects, if any, \
         are already on disk); resend the task if it produced nothing."
    )
}

/// v0.8.x (concurrency review §4.1 P2) — the ONE-SHOT "turn went silent"
/// warn-only heads-up, folded from the old detached per-turn
/// `spawn_turn_timeout_watchdog` task into the session's own event pump (see
/// `spawn_event_pump`'s watchdog-tick branch, which calls this once idle time
/// reaches the configured window). Content/shape is byte-identical to the
/// pre-fold task. **NEVER interrupts** the turn, on ANY protocol (tmux / rmux
/// / stream-json) — red line: 永不主动 kill long sessions/turns. A long
/// SILENT command (a benchmark, a big build) is real work; mis-killing it
/// would be worse than a stray heads-up. The user `/stop`s if it is genuinely
/// stuck.
fn emit_turn_stall_warning(
    tx: &GatewayEventSink,
    session: &GatewaySession,
    turn_id: &str,
    timeout: std::time::Duration,
    progress_path: Option<&Path>,
) {
    let session_id = session.id.as_str();
    if let Some(progress_path) = progress_path {
        let ev = patele_core::progress::build_chat_turn_timeout_event(
            &session.role,
            session_id,
            &session.project,
            turn_id,
            timeout.as_secs(),
        );
        if let Err(err) = patele_core::progress::append_event(progress_path, &ev) {
            tracing::warn!(
                session = %session_id,
                path = %progress_path.display(),
                error = %err,
                "turn-watchdog: failed to append chat_turn_timeout progress event"
            );
        }
    }
    // v0.8.18 (owner request) — WARN-ONLY: never interrupt. A turn that
    // produced NO events for the whole window is FLAGGED, not killed — a
    // long silent command (a benchmark, a big build) is real work, and an
    // `esc` here mis-kills it. The user `/stop`s if it is genuinely stuck.
    let target = pump_target(session);
    // Carry the two facts patele actually owns about the silence: how long the
    // turn has been running and what the last thing it did was. Without them
    // the warning cannot be told apart from a legitimately quiet build — and a
    // vendor hung in its own internal retry loop (pi's 429 backoff reports
    // nothing on the ACP wire) reads as "last seen: a tool call 16m ago", which
    // is diagnosable.
    let elapsed = session
        .turn_started_at
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|start| format!(" (running {})", humanize_dur(start.elapsed())))
        .unwrap_or_default();
    let last_seen = session
        .latest_activity
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|a| !a.trim().is_empty())
        .map(|a| format!(" Last observed activity: {a}."))
        .unwrap_or_else(|| " No activity was ever observed for this turn.".into());
    let content = format!(
        "⏱️ turn {turn_id} went silent for {timeout:?} for {session_id}{elapsed} — no tokens, \
         tool calls or progress.{last_seen} Heads-up only — the watchdog does NOT interrupt it \
         (a long command like a benchmark legitimately emits no events, and a vendor stuck in \
         its own retry loop reports nothing either). If it is truly stuck, `/stop` the session; \
         tune the window via PATELE_IM_GATEWAY_TURN_TIMEOUT_MS (0 = off)."
    );
    let _ = tx.send(GatewayEvent {
        // A heads-up about a turn that is still running, not its end (#209).
        interim: true,
        id: format!("gateway-timeout-{session_id}-{turn_id}"),
        channel: target.channel,
        chat_id: target.chat_id,
        thread_ts: target.thread,
        content,
        kind: GatewayEventKind::Answer,
        attachments: Vec::new(),
        options: Vec::new(),
        status: None,
        sid: Some(session_id.to_string()),
        slug: Some(session.project.clone()),
    });
}

/// Reply for a DM that could bind to more than one registered-bot
/// template: ask the user to pick a handle instead of guessing.
fn format_ambiguous_dm_reply(available: &[String]) -> String {
    if available.is_empty() {
        return "No bots available in this chat.".to_string();
    }
    let mentions: Vec<String> = available.iter().map(|h| format!("@{h}")).collect();
    format!(
        "Multiple bots in this chat. Specify one: {}",
        mentions.join(" ")
    )
}

/// Build the turn text for an inbound message (V0.8.4 P2a). With no
/// attachments it is the payload unchanged (today's behavior). With
/// attachments, wrap it in a `<channel …>` provenance tag whose
/// `image_path` / `file_path` attribute names each staged file, so the
/// agent `Read`s it. The Read convention itself is taught by the daemon's
/// MCP server instructions (a bare `pi` won't auto-Read otherwise).
fn wrap_inbound(
    channel: &str,
    chat_id: &str,
    user_id: &str,
    message_id: &str,
    payload: &str,
    attachments: &[ChannelAttachment],
) -> String {
    if attachments.is_empty() {
        return payload.to_string();
    }
    let mut attrs = format!(
        "source=\"{channel}\" chat_id=\"{chat_id}\" user=\"{user_id}\" message_id=\"{message_id}\""
    );
    let mut extra_lines = Vec::new();
    for (i, att) in attachments.iter().enumerate() {
        if i == 0 {
            let key = crate::transport::attachment_path_key(att.kind);
            attrs.push_str(&format!(" {key}=\"{}\"", att.local_path));
        } else {
            extra_lines.push(crate::transport::attachment_line(att));
        }
    }
    let body = if extra_lines.is_empty() {
        payload.to_string()
    } else {
        format!("{payload}\n{}", extra_lines.join("\n"))
    };
    format!("<channel {attrs}>\n{body}\n</channel>")
}

/// v0.8.7 (FIX-2) — fail fast when a create path names a role that has no
/// `.claude/agents/<role>.md` under the project dir, so we never spawn
/// `pi --agent <undefined>` (a live-but-brainless pane that never produces
/// a forwardable turn). Mirrors the `read_role` existence check `/role`
/// already applies on a role switch.
///
/// Exemption: when the project's `.claude/agents/` directory does NOT exist at
/// all, validation is SKIPPED. A real patele project always has that dir
/// (`patele init` seeds `cto.md` into it), so in production the dir is present
/// and the check is strict. The skip exists for the gateway's many unit /
/// integration tests that spawn against bare fake project dirs (e.g.
/// `/tmp/alpha`) with a `FakeAdapter` and no seeded agents — those exercise
/// routing, not personas, and shouldn't be forced to scaffold a role tree.
fn ensure_role_exists(cwd: &std::path::Path, role: &str) -> Result<Option<RoleDetail>> {
    // v0.8.8 F2 — 空 role = 显式 roleless(裸 pi 自读项目 CLAUDE.md):跳过
    // 存在性校验。必须在 `read_role` 之前(`read_role("")` 会因 charset 校验
    // bail → `.ok().flatten()` 折成 None → 误报 RoleNotFound)。
    if role.is_empty() {
        return Ok(None);
    }
    // No agents dir → uninitialized / test project; skip (see doc comment).
    if !patele_core::agents_dir(cwd).exists() {
        return Ok(None);
    }
    // `read_role` returns Err on a bad name (charset / traversal) and Ok(None)
    // when the file is absent — both mean "no such role" here.
    // v0.8.7 review-fix (R-M6): surface a typed `RoleNotFound` (via anyhow) so
    // the web create handler can map it to a 4xx instead of a blanket 500.
    match patele_core::read_role(cwd, role) {
        Ok(Some(detail)) => Ok(Some(detail)),
        Ok(None) | Err(_) => Err(RoleNotFound {
            role: role.to_string(),
        }
        .into()),
    }
}

/// Where the thread-generation counter must resume from.
///
/// `docs-local/issues/#14②` — the counter hands out values that get written
/// into durable records (`status.json` stamps, `meta.model_pinned_generation`),
/// so it may only ever move FORWARD. `file` is the persisted counter:
/// `None` = the file is missing, `Some(Err(..))` = present but unparseable.
/// `floor` is the highest generation any record already claims.
///
/// The two on-disk reads the thread-generation floor is computed from.
///
/// A trait only so the FAILURE paths are testable: a `chmod 000` fixture is a
/// no-op for root, which is precisely the uid CI runs as, so the logic would go
/// unexercised exactly where it is checked. Production is
/// [`DiskSessionRecords`]; a test supplies a reader that fails on demand.
trait SessionRecordReader {
    fn metas(&self, project_dir: &Path) -> (Vec<SessionMeta>, Vec<(PathBuf, std::io::Error)>);
    fn status(
        &self,
        project_dir: &Path,
        sid: &str,
    ) -> Result<Option<patele_harness::ThreadStatus>, std::io::Error>;
}

/// The real thing: `meta.json` + `status.json` off disk, failures reported.
struct DiskSessionRecords;

impl SessionRecordReader for DiskSessionRecords {
    fn metas(&self, project_dir: &Path) -> (Vec<SessionMeta>, Vec<(PathBuf, std::io::Error)>) {
        patele_harness::list_session_metas_reporting(project_dir)
    }

    fn status(
        &self,
        project_dir: &Path,
        sid: &str,
    ) -> Result<Option<patele_harness::ThreadStatus>, std::io::Error> {
        patele_harness::execution::session_status::read_status_file_reporting(project_dir, sid)
    }
}

/// A healthy file (at or above the floor) is taken verbatim — normal operation
/// never consults the clock, so a backwards clock step can never lower a
/// generation. Only the RECOVERY branches bring `now_secs` (unix seconds) in,
/// and only through `max`, which can only raise:
///
/// - file behind the floor → `max(floor, now_secs)`
/// - file missing or corrupt → `max(floor, now_secs) + 1`, since nothing then
///   says the floor value itself was not already handed out.
///
/// The clock is what makes a recovery safe for records we could NOT read — a
/// permission-denied or satellite project whose sessions still carry stamps and
/// pins. Every generation issued before a recovery is a small dense counter
/// value, orders of magnitude below unix-seconds, so a recovered counter is
/// provably above every stamp on disk whether or not the scan could see it. The
/// price is that generations stop being dense after the first recovery; they
/// are opaque `u64` and nothing depends on their size.
///
/// `saw_everything` is the third input and it is not a detail: a floor is only
/// a floor if the scan could read every record. When ANY meta or `status.json`
/// was unreadable, the floor is a lower bound on something we cannot bound, so
/// even a healthy counter file is not trusted and the clock recovery applies.
/// The honest posture is that we never certify a floor we could not fully see.
///
/// Consequence, stated plainly: an install that always has an unreadable
/// project — a satellite whose `.patele/` lives on another host by design — is
/// effectively clock-floored on every boot. Its generations jump to
/// ~unix-seconds once and stay monotonic from there. They are opaque `u64`,
/// nothing reads them as a count, and no generation is ever reused.
///
/// Returns `(next, recovered)`; `recovered` is true whenever the file did not by
/// itself justify the answer, and the caller persists + reports it.
fn recovered_generation_counter(
    file: Option<Result<u64, std::num::ParseIntError>>,
    floor: u64,
    now_secs: u64,
    saw_everything: bool,
) -> (u64, bool) {
    match file {
        // The only clock-free branch: a healthy counter over a floor we could
        // certify end to end.
        Some(Ok(value)) if value >= floor && saw_everything => (value, false),
        // Rolled back, or resting on a floor we could not certify.
        Some(Ok(value)) => (value.max(floor).max(now_secs), true),
        // Missing or corrupt: no evidence the floor value was not already used.
        _ => (floor.max(now_secs).saturating_add(1), true),
    }
}

/// Unix seconds, or `0` if the clock is before the epoch. Only ever used to
/// RAISE a recovered generation counter (see `recovered_generation_counter`).
fn unix_seconds_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn role_model_id(detail: Option<&RoleDetail>) -> Option<String> {
    detail
        .and_then(|d| d.frontmatter.get("model"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The reasoning effort a re-spawn of `sid` must come back on, from the
/// session's `status.json` — what the VENDOR last reported applying, written
/// by the harness status tap at every turn boundary ("observe, don't echo").
///
/// `None` when the session never ran a turn, or when the vendor has no effort
/// axis; the caller then falls back to `meta.effort` (what the spawn asked
/// for). See [`respawn_tuning`] for why the observation outranks the request.
///
/// Deliberately generation-BLIND, unlike the model: the reasoning level belongs
/// to the session rather than to any one of its threads, and `/role` carries it
/// across by design (daef69b0). A retired thread's effort is still this
/// session's effort.
fn observed_effort(status: Option<&ThreadStatus>) -> Option<String> {
    status
        .and_then(|s| s.effort.as_deref())
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
}

/// The `(model_id, effort)` a re-spawn must come back on, in ONE precedence
/// shared by every re-spawn path: what the vendor last REPORTED (`status.json`)
/// → what the spawn REQUESTED (`meta.json`) → the role's frontmatter (model
/// only; effort has no role default, and the vendor default is the honest
/// answer when the session never named one).
///
/// `docs-local/issues/#14②` — the observation has to outrank the request,
/// because only the request is frozen at spawn time. `meta.model` /
/// `meta.effort` are written once, at spawn (and on `/role`); a mid-session
/// `/model claude-fable-5-1[1m]` or an effort the vendor resolved for itself
/// never reaches them, so an idle release + cold resume silently came back on
/// a different model and effort than the session had been running — with a
/// live sid and no signal that anything had changed. `status.json` only ever
/// holds what the vendor itself said, so it is never a wish, and it is the
/// only persisted home of the `[1m]` tag (the translator carries the bare API
/// id into `meta.observed_model`). `persisted_session_model` filters the
/// vendor's own unresolved `"default"` picker label and legacy `<synthetic>` markers,
/// so a placeholder can never reach `--model`.
///
/// The status.json rung is not new: it was read by the pre-Wave-2 restore path
/// and was dropped as collateral when `084d17d6` retired
/// `gateway-state.json`'s sessions vec, which re-sourced the model from the
/// new `meta.json` SoT and never re-added it.
///
/// A sid outlives its threads, so an observation is only trusted for the MODEL
/// when it is stamped with at least `meta.model_pinned_generation` — the
/// generation of the thread whose model came from a request instead
/// ([`SessionMeta::model_pinned_generation`]). A late write by the retired
/// generation N can never satisfy `>= N+1`, and the new thread's first report
/// satisfies it forever, so the pin resolves itself and nothing has to clear
/// it — no gating, no abort ordering, no check/write race to lose.
///
/// An UNSTAMPED observation (`generation: None`: a file written before the
/// stamp existed, or by a spawn with no generation) satisfies no pin. With no
/// pin set it is trusted as before, which is what an idle release + resume
/// needs; with a pin set it is skipped, because it cannot prove it came from
/// the thread the pin is waiting for.
fn respawn_tuning(
    project_dir: &Path,
    sid: &str,
    model: RespawnModel<'_>,
    meta: &RespawnMetaTuning,
) -> (Option<String>, Option<String>) {
    let status = patele_harness::execution::session_status::read_status_file(project_dir, sid);
    let model_id = match model {
        RespawnModel::Replay { role_detail } => meta
            .observed_model_within_pin(project_dir, sid, status.as_ref())
            .or_else(|| meta.model.clone())
            .or_else(|| role_model_id(role_detail)),
        RespawnModel::FromRole(role_model) => role_model,
    };
    (
        model_id,
        observed_effort(status.as_ref()).or_else(|| meta.effort.clone()),
    )
}

/// The `meta.json` half of [`respawn_tuning`]'s inputs — what the last spawn
/// REQUESTED, plus the generation from which an observed model counts.
#[derive(Debug, Default)]
struct RespawnMetaTuning {
    model: Option<String>,
    effort: Option<String>,
    model_pinned_generation: Option<u64>,
}

impl RespawnMetaTuning {
    fn from_meta(meta: &SessionMeta) -> Self {
        Self {
            model: meta.model.clone(),
            effort: meta.effort.clone(),
            model_pinned_generation: meta.model_pinned_generation,
        }
    }

    /// The observed model, if the observation is recent enough to count.
    fn observed_model_within_pin(
        &self,
        project_dir: &Path,
        sid: &str,
        status: Option<&ThreadStatus>,
    ) -> Option<String> {
        let satisfies_pin = match self.model_pinned_generation {
            None => true,
            Some(pinned) => status
                .and_then(|s| s.generation)
                .is_some_and(|g| g >= pinned),
        };
        // `persisted_session_model` owns the placeholder filter (empty ids,
        // legacy `<synthetic>` markers), so it stays the one reader that
        // decides what is a usable model id.
        satisfies_pin
            .then(|| patele_harness::persisted_session_model(project_dir, sid))
            .flatten()
    }
}

/// Where a re-spawn's MODEL comes from. The effort axis has no such split —
/// it belongs to the session, never to the role.
enum RespawnModel<'a> {
    /// Replay the session's own model: what the vendor last reported, else
    /// what the spawn asked for, else the role's frontmatter.
    Replay { role_detail: Option<&'a RoleDetail> },
    /// `/role` — the NEW role's frontmatter decides, and `None` (an unpinned
    /// role) genuinely means the vendor default. That is the point of the
    /// command, so no other rung may override it. The caller also records the
    /// new thread's generation in `meta.model_pinned_generation`, so the
    /// retired thread's observation stops counting for the model until the new
    /// one reports.
    FromRole(Option<String>),
}

/// Resolve a session pump's live reply target, honoring a `/cd`-updated
/// `reply_to` and falling back to the owner. The key carries the session's
/// thread (on a channel that threads sessions), so every event built from it
/// stamps `thread_ts` from it and lands in that thread.
fn pump_target(session: &GatewaySession) -> ChatKey {
    session
        .reply_to
        .lock()
        .map(|target| target.clone())
        .unwrap_or_else(|_| session.owner.clone())
}

/// Whether a submission's reply route goes in BEFORE the vendor is handed the
/// line. A turn it starts can speak before the submit call returns, so its
/// route must already stand; a human's line re-addresses the session either
/// way. Only an internal line arriving while a turn runs waits for the
/// adapter's disposition ([`address_submission`]) — it may not be the running
/// turn's question at all (#242).
fn addresses_before_submit(origin: TurnOrigin, turn_in_flight: bool) -> bool {
    origin == TurnOrigin::User || !turn_in_flight
}

/// Whether `session` has a vendor turn running (the gateway's own marker:
/// stamped at submit, opened again by the pump on `TurnStarted`, cleared at
/// the boundary).
fn session_turn_in_flight(session: &GatewaySession) -> bool {
    session
        .turn_started_at
        .lock()
        .map(|started| started.is_some())
        .unwrap_or(false)
}

/// Book an accepted submission on `session` and install the reply route it
/// re-addresses the session to, if any — the one rule every submit path
/// shares ([`TurnOrigins::record`]).
fn address_submission(
    session: &GatewaySession,
    turn_id: &str,
    origin: TurnOrigin,
    disposition: TurnDisposition,
    route: &ChatKey,
) {
    let now = session.turn_origins.lock().ok().and_then(|mut origins| {
        origins.record(turn_id.to_string(), origin, disposition, route.clone())
    });
    if let Some(route) = now {
        if let Ok(mut target) = session.reply_to.lock() {
            *target = route;
        }
    }
}

/// The pump saw `turn_id` open: a parked internal line now answers to the
/// route it was submitted with ([`TurnOrigins::open`]).
fn open_turn_route(session: &GatewaySession, turn_id: &str) {
    let opened = session
        .turn_origins
        .lock()
        .ok()
        .and_then(|mut origins| origins.open(turn_id));
    if let Some(route) = opened {
        if let Ok(mut target) = session.reply_to.lock() {
            *target = route;
        }
    }
}

fn take_turn_origin(session: &GatewaySession, turn_id: Option<&str>) -> TurnOrigin {
    let Ok(mut origins) = session.turn_origins.lock() else {
        return TurnOrigin::Internal;
    };
    origins.take(turn_id)
}

/// Who asked the question this session is answering right now (v0.10.1) — the
/// delivery-side view of [`TurnOrigins`]. A poisoned lock reads as `User`: the
/// fail-open direction is to deliver.
fn latest_turn_origin(session: &GatewaySession) -> TurnOrigin {
    session
        .turn_origins
        .lock()
        .map(|o| o.latest)
        .unwrap_or(TurnOrigin::User)
}

fn contextual_answer(
    sid: &str,
    project: &str,
    vendor: AgentVendor,
    role: &str,
    text: &str,
) -> String {
    format!("[{sid} {project} {} {role}] {text}", vendor_str(vendor))
}

fn web_owner_im_target(paths: &PatelePaths, owner: &ChatKey) -> Option<(String, String)> {
    if owner.channel != "user" {
        return None;
    }
    if owner.chat_id == "web-api" {
        let credentials = crate::credentials::load(Some(&paths.im_credentials_path())).ok()?;
        let telegram = credentials.telegram?;
        if telegram.bot_token.trim().is_empty() {
            return None;
        }
        let chat_id = telegram
            .allowed_chat_ids
            .first()
            .filter(|chat_id| !chat_id.trim().is_empty())?;
        return Some(("telegram".to_string(), chat_id.clone()));
    }
    crate::mcp::dispatch::user_delivery_target(paths, &owner.chat_id).ok()
}

#[allow(clippy::too_many_arguments)]
fn mirror_internal_web_answer(
    tx: &GatewayEventSink,
    paths: Option<&PatelePaths>,
    session: &GatewaySession,
    reply_to: &ChatKey,
    origin: TurnOrigin,
    session_id: &str,
    seq: u64,
    text: &str,
) {
    if origin != TurnOrigin::Internal || reply_to.channel != "web" || session.parent_sid.is_some() {
        return;
    }
    // `session.owner` is authoritative: ownership is settled once at spawn
    // (`plan_new_session` inherits the project principal) and repaired at
    // rebuild (`plan_session_rebuild` re-reads it from the project SoT), so
    // there is no live session left whose owner could point at the wrong
    // mailbox. Re-deriving it from `ProjectState` here would be a compat shim
    // for metadata this repo explicitly does not migrate (§五.3/§五.4) — and a
    // second home for the ownership rule, on the delivery hot path.
    let Some((channel, chat_id)) = paths.and_then(|p| web_owner_im_target(p, &session.owner))
    else {
        return;
    };
    let _ = tx.send_delivery_only(GatewayEvent {
        interim: false,
        id: format!("gateway-mirror-{session_id}-{seq}"),
        channel,
        chat_id,
        thread_ts: None,
        content: contextual_answer(
            session_id,
            &session.project,
            session.vendor,
            &session.role,
            text,
        ),
        kind: GatewayEventKind::Answer,
        attachments: Vec::new(),
        options: Vec::new(),
        status: None,
        sid: Some(session_id.to_string()),
        slug: Some(session.project.clone()),
    });
}

/// Send one `Progress` gateway event with the given rendered `content`.
/// Returns `false` only if the sink is closed (pump should stop). Sync
/// (unbounded send), so it never holds a lock across an await.
fn emit_progress(
    tx: &GatewayEventSink,
    session: &GatewaySession,
    session_id: &str,
    epoch: u64,
    content: &str,
    done: bool,
) -> bool {
    let target = pump_target(session);
    let status_key = format!("{session_id}-{epoch}");
    // `send` returns false only when the mpsc consumer is gone; surface that as
    // emit_progress's "sink closed → pump should stop" signal.
    tx.send(GatewayEvent {
        interim: false,
        id: format!("gateway-progress-{status_key}"),
        channel: target.channel,
        chat_id: target.chat_id,
        thread_ts: target.thread,
        content: content.to_string(),
        sid: Some(session_id.to_string()),
        slug: Some(session.project.clone()),
        kind: GatewayEventKind::Progress { status_key, done },
        attachments: Vec::new(),
        options: Vec::new(),
        status: None,
    })
}

/// Keep a finished step for the web inspector: remember what a step started
/// with, and append the record once it completes. A tool step is written
/// once; a reasoning step again whenever its text has grown (an ACP turn
/// reports one thought that keeps growing), the newest record winning on
/// read. A write failure loses inspector detail only, so it is logged, never
/// raised.
fn record_finished_step(
    project_dir: Option<&std::path::Path>,
    session_id: &str,
    evt: &ThreadEvent,
    activity: &SessionActivity,
    step_inputs: &mut HashMap<String, String>,
    steps_recorded: &mut HashMap<String, usize>,
) {
    let Some(project_dir) = project_dir else {
        return;
    };
    if let ThreadEvent::ItemStarted { item } = evt {
        if let Some(input) = crate::progress::step_input(&item.details) {
            step_inputs.insert(item.id.clone(), input);
        }
    }
    let recorded = steps_recorded.get(&activity.step_id).copied();
    if recorded.is_some() && activity.kind != ActivityKind::Thinking {
        return;
    }
    let started = step_inputs.get(&activity.item_id).map(String::as_str);
    let Some(record) = crate::progress::finished_step(evt, &activity.step_id, started) else {
        return;
    };
    let size = record.output.as_deref().map_or(0, str::len);
    if recorded.is_some_and(|prev| size <= prev) {
        return;
    }
    steps_recorded.insert(activity.step_id.clone(), size);
    step_inputs.remove(&activity.item_id);
    if let Err(err) =
        patele_harness::execution::turns_mirror::append_step(project_dir, session_id, record)
    {
        tracing::warn!(sid = %session_id, %err, "recording a finished step failed");
    }
}

/// Emit one structured `Activity` gateway event (v0.8.19) for the given
/// step, keyed to the same progress `status_key` as the turn's folded
/// status. IM drops it (a strict no-op arm); web renders it. The `content`
/// mirrors the summary so a generic consumer still has a human line.
/// Returns `false` only if the sink is closed (pump should stop).
fn emit_activity(
    tx: &GatewayEventSink,
    session: &GatewaySession,
    session_id: &str,
    epoch: u64,
    activity: SessionActivity,
) -> bool {
    let target = pump_target(session);
    let status_key = format!("{session_id}-{epoch}");
    let content = activity.summary.clone();
    tx.send(GatewayEvent {
        interim: false,
        id: format!("gateway-activity-{status_key}-{}", activity.item_id),
        channel: target.channel,
        chat_id: target.chat_id,
        thread_ts: target.thread,
        content,
        sid: Some(session_id.to_string()),
        kind: GatewayEventKind::Activity {
            status_key,
            activity,
        },
        attachments: Vec::new(),
        options: Vec::new(),
        status: None,
        slug: Some(session.project.clone()),
    })
}

/// Render the fold and flush it as a progress update, **skipping** a
/// redundant edit whose text is unchanged (avoids Telegram's "message is
/// not modified" 400). Updates the pump's throttle bookkeeping
/// (`last_sent` / `last_emit` / `dirty`). Returns `false` if the sink
/// closed.
#[allow(clippy::too_many_arguments)]
fn flush_progress(
    tx: &GatewayEventSink,
    session: &GatewaySession,
    session_id: &str,
    epoch: u64,
    fold: &crate::progress::ProgressFold,
    last_sent: &mut Option<String>,
    last_emit: &mut Option<std::time::Instant>,
    dirty: &mut bool,
) -> bool {
    *last_emit = Some(std::time::Instant::now());
    *dirty = false;
    let content = fold.render();
    if !fold.done() && last_sent.as_deref() == Some(content.as_str()) {
        return true; // no visible change → don't spend an edit
    }
    let ok = emit_progress(tx, session, session_id, epoch, &content, fold.done());
    if ok {
        *last_sent = Some(content);
    }
    ok
}

/// Whether IM progress status messages are enabled (default on). Set
/// `PATELE_IM_PROGRESS=off` to fall back to answers-only.
fn progress_enabled() -> bool {
    !matches!(
        std::env::var("PATELE_IM_PROGRESS").ok().as_deref(),
        Some("off") | Some("0") | Some("false")
    )
}

/// Minimum interval between status-message edits (default 800ms — lowered
/// from 1500ms for snappier activity updates; the live daemon showed ZERO
/// Telegram 429 backoff at the old rate, and each edit still pays a ~0.5s
/// platform round-trip so this stays comfortably under the edit rate-limit).
/// Override with `PATELE_IM_PROGRESS_THROTTLE_MS`; `=0` makes every step emit,
/// for deterministic tests that don't rely on sleeps.
fn progress_throttle() -> std::time::Duration {
    let ms = std::env::var("PATELE_IM_PROGRESS_THROTTLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(800);
    std::time::Duration::from_millis(ms)
}

#[allow(dead_code)]
fn async_event_text(evt: &ThreadEvent) -> Option<String> {
    match evt {
        // the legacy harness streams the agent message as `ItemUpdated` deltas *and* a
        // final `ItemCompleted` carrying the full text (verified against a
        // live `legacy harness app-server`: a delta "391" followed by a completed
        // "391"). Forward ONLY the final, else every legacy harness chat turn is
        // doubled — a fragment per delta plus a duplicate final message.
        // Pi emits its reply solely as `ItemCompleted{AgentMessage}`
        // (its `ItemUpdated` carries `Reasoning`), so dropping the delta
        // arm is a no-op for Pi.
        ThreadEvent::ItemCompleted { item } => match &item.details {
            ThreadItemDetails::AgentMessage(text) if !text.is_empty() => Some(text.clone()),
            _ => None,
        },
        ThreadEvent::TurnFailed { err, .. } | ThreadEvent::Error(err) => Some(err.message.clone()),
        ThreadEvent::ItemUpdated { .. }
        | ThreadEvent::ThreadStarted { .. }
        | ThreadEvent::TurnStarted { .. }
        | ThreadEvent::TurnCompleted { .. }
        | ThreadEvent::ItemStarted { .. } => None,
    }
}

/// What woke the event pump's stream branch: the vendor, or the deadline of
/// text it is holding (#209).
enum PumpWake {
    /// The vendor stream's next item (`None` = the stream ended).
    Vendor(Option<ThreadEvent>),
    /// Held text has waited one heartbeat with the vendor silent.
    HoldDue,
}

/// The vendor's next event, or [`PumpWake::HoldDue`] once `hold_deadline`
/// passes first. Both halves are cancel-safe (a stream's `next` and a sleep),
/// so losing the pump's outer `select!` to another branch drops nothing.
async fn next_pump_wake(
    events: &mut futures::stream::BoxStream<'static, ThreadEvent>,
    hold_deadline: Option<Instant>,
) -> PumpWake {
    let Some(deadline) = hold_deadline else {
        return PumpWake::Vendor(events.next().await);
    };
    tokio::select! {
        biased;
        evt = events.next() => PumpWake::Vendor(evt),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => PumpWake::HoldDue,
    }
}

/// The event a due hold is carried through the pump as. It matches no arm
/// that reads vendor facts — no answer, no boundary, no accounting — and the
/// pump skips every vendor-only step for it, so it can only release what is
/// already held.
fn hold_due_marker() -> ThreadEvent {
    ThreadEvent::ItemUpdated {
        item: patele_harness::ThreadItem {
            id: String::new(),
            details: ThreadItemDetails::Reasoning(String::new()),
        },
    }
}

/// Fold held messages into ONE delivery, paragraph by paragraph. Returns the
/// folded text (`None` when nothing was held) and, when more than one message
/// was folded, the last of them — the text after the turn's last tool call,
/// which is what its boundary names as the conclusion when the vendor names
/// none (issue #196).
fn fold_held(held: Vec<String>) -> (Option<String>, Option<String>) {
    let held: Vec<String> = held
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect();
    match held.len() {
        0 => (None, None),
        1 => (held.into_iter().next(), None),
        _ => {
            let last = held.last().cloned();
            let text = held
                .iter()
                .map(|part| part.trim())
                .collect::<Vec<_>>()
                .join("\n\n");
            (Some(text), last)
        }
    }
}

/// Canonical terminal failure carried by an event, independent of vendor.
/// The ADAPTER's execution-turn id an event carries, when it has one.
/// `Error` carries none — the pump pairs it with the turn it knows is open.
fn thread_event_turn_id(evt: &ThreadEvent) -> Option<&str> {
    match evt {
        ThreadEvent::TurnStarted { turn_id, .. }
        | ThreadEvent::TurnCompleted { turn_id, .. }
        | ThreadEvent::TurnFailed { turn_id, .. } => Some(turn_id.as_str()),
        _ => None,
    }
}

/// What the vendor still holds at this boundary.
///
/// Only a SUCCESS boundary can carry a hold ([`patele_harness::TurnContinuation`]
/// `Pending` / `Replay`): the turn was real and billed but may have answered
/// nobody. Everything else is settled, including a failure: a later
/// continuation turn does not repair a failed one, and leaving a parent waiting
/// on a request that already failed is the worse error (GitHub #198/#199).
fn turn_boundary_continuation(evt: &ThreadEvent) -> patele_harness::TurnContinuation {
    match evt {
        ThreadEvent::TurnCompleted { continuation, .. } => *continuation,
        _ => patele_harness::TurnContinuation::Settled,
    }
}

fn thread_event_failure(evt: &ThreadEvent) -> Option<&patele_harness::ThreadErrorEvent> {
    match evt {
        ThreadEvent::TurnFailed { err, .. } | ThreadEvent::Error(err) => Some(err),
        _ => None,
    }
}

/// Accounting carried by a vendor turn's terminal boundary. Successful and
/// failed turns deliberately share this projection so every paid token reaches
/// the same existing `chat_turn_completed` ledger row without changing the
/// progress schema.
///
/// Both arms bind ONLY the three accounting fields and ignore the rest of the
/// payload: whether a turn is billed is a property of its boundary, never of
/// what it said. GitHub #197 — issue #196 added `TurnCompleted.conclusion` and
/// this arm was written `conclusion: None`, a value pattern, so every Pi
/// turn that narrated before its receipt (nearly every working turn) stopped
/// producing a ledger row, an experience row, usage on its transcript row and
/// any meta token/cost fold. `..` keeps a field added tomorrow from un-billing
/// a turn the same way.
fn turn_terminal_accounting(
    evt: &ThreadEvent,
) -> Option<(&str, &patele_harness::UnifiedTokenUsage, Option<&str>)> {
    match evt {
        ThreadEvent::TurnCompleted {
            turn_id,
            usage,
            model,
            ..
        }
        | ThreadEvent::TurnFailed {
            turn_id,
            usage,
            model,
            ..
        } => Some((turn_id, usage, model.as_deref())),
        _ => None,
    }
}

#[cfg(test)]
mod turn_terminal_accounting_tests {
    use super::*;
    use patele_harness::{ThreadItem, ThreadItemDetails, UnifiedTokenUsage};

    fn usage() -> UnifiedTokenUsage {
        UnifiedTokenUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            ..Default::default()
        }
    }

    /// GitHub #197 A — what a turn *said* must never decide whether it is
    /// billed. `TurnCompleted.conclusion` (issue #196) is payload: it is
    /// `Some` for every Pi turn that narrated before its receipt, i.e.
    /// nearly every real working turn. Matching it by value here silently
    /// dropped the ledger row, the experience row, the usage on the final
    /// transcript row and the whole meta fold for those turns. The arm binds
    /// only the three accounting fields and ignores the rest, so a field added
    /// to this event tomorrow cannot un-bill a turn either.
    #[test]
    fn accounting_ignores_the_turns_conclusion_payload() {
        for conclusion in [None, Some("READY · checks GREEN".to_string())] {
            let evt = ThreadEvent::TurnCompleted {
                turn_id: "t1".into(),
                usage: usage(),
                model: Some("claude-sonnet-4-6".into()),
                conclusion: conclusion.clone(),
                continuation: patele_harness::TurnContinuation::Settled,
            };
            let (turn_id, usage, model) = turn_terminal_accounting(&evt).unwrap_or_else(|| {
                panic!("a completed turn is accounted whatever it concluded: {conclusion:?}")
            });
            assert_eq!(turn_id, "t1");
            assert_eq!(usage.total(), 1_500);
            assert_eq!(model, Some("claude-sonnet-4-6"));
        }
    }

    /// A failed turn burned tokens too, and carries no conclusion to confuse
    /// the arm — pinned so the or-pattern keeps both halves.
    #[test]
    fn accounting_covers_the_failed_boundary() {
        let evt = ThreadEvent::TurnFailed {
            turn_id: "t2".into(),
            err: patele_harness::ThreadErrorEvent {
                kind: "turn_failed".into(),
                message: "output truncated".into(),
            },
            usage: usage(),
            model: Some("vendor-reported-model".into()),
        };
        let (turn_id, usage, model) =
            turn_terminal_accounting(&evt).expect("a failed turn is accounted");
        assert_eq!(turn_id, "t2");
        assert_eq!(usage.total(), 1_500);
        assert_eq!(model, Some("vendor-reported-model"));
    }

    /// Only a terminal boundary is a billing event; mid-turn traffic is not.
    #[test]
    fn accounting_ignores_non_terminal_events() {
        assert!(turn_terminal_accounting(&ThreadEvent::TurnStarted {
            turn_id: "t3".into(),
            opening: patele_harness::TurnOpening::Submitted,
        })
        .is_none());
        assert!(turn_terminal_accounting(&ThreadEvent::ItemCompleted {
            item: ThreadItem {
                id: "m1".into(),
                details: ThreadItemDetails::AgentMessage("hi".into()),
            },
        })
        .is_none());
    }
}

/// Whether this item is long-running work that can legitimately go silent
/// between start and complete (tools, shell, search — not the final answer).
fn is_openable_work_item(details: &ThreadItemDetails) -> bool {
    matches!(
        details,
        ThreadItemDetails::ToolCall { .. }
            | ThreadItemDetails::CommandExecution { .. }
            | ThreadItemDetails::WebSearch { .. }
            | ThreadItemDetails::FileChange { .. }
    )
}

/// Maintain the set of in-flight tool/command item ids for the silence
/// watchdog. Start opens, complete closes, turn boundary clears all.
fn track_open_work_items(open: &mut std::collections::HashSet<String>, evt: &ThreadEvent) {
    match evt {
        ThreadEvent::ItemStarted { item } if is_openable_work_item(&item.details) => {
            open.insert(item.id.clone());
        }
        ThreadEvent::ItemCompleted { item } if is_openable_work_item(&item.details) => {
            open.remove(&item.id);
        }
        ThreadEvent::TurnCompleted { .. }
        | ThreadEvent::TurnFailed { .. }
        | ThreadEvent::Error(_) => {
            open.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
mod open_work_items_tests {
    use super::*;
    use patele_harness::{ThreadItem, ThreadItemDetails, UnifiedTokenUsage};

    #[test]
    fn open_work_tracks_tool_start_complete_and_clears_on_turn_end() {
        let mut open = std::collections::HashSet::new();
        track_open_work_items(
            &mut open,
            &ThreadEvent::ItemStarted {
                item: ThreadItem {
                    id: "tc1".into(),
                    details: ThreadItemDetails::ToolCall {
                        name: "Bash".into(),
                        args: serde_json::json!({}),
                        output: None,
                    },
                },
            },
        );
        assert!(open.contains("tc1"));
        // Answer deltas are not open work.
        track_open_work_items(
            &mut open,
            &ThreadEvent::ItemUpdated {
                item: ThreadItem {
                    id: "msg".into(),
                    details: ThreadItemDetails::AgentMessage("draft".into()),
                },
            },
        );
        assert_eq!(open.len(), 1);
        track_open_work_items(
            &mut open,
            &ThreadEvent::ItemCompleted {
                item: ThreadItem {
                    id: "tc1".into(),
                    details: ThreadItemDetails::ToolCall {
                        name: "Bash".into(),
                        args: serde_json::json!({}),
                        output: None,
                    },
                },
            },
        );
        assert!(open.is_empty());
        track_open_work_items(
            &mut open,
            &ThreadEvent::ItemStarted {
                item: ThreadItem {
                    id: "tc2".into(),
                    details: ThreadItemDetails::CommandExecution {
                        cmd: "sleep 600".into(),
                        status: "running".into(),
                        output: None,
                    },
                },
            },
        );
        assert!(open.contains("tc2"));
        track_open_work_items(
            &mut open,
            &ThreadEvent::TurnCompleted {
                turn_id: "t1".into(),
                usage: UnifiedTokenUsage::default(),
                model: None,
                conclusion: None,
                continuation: patele_harness::TurnContinuation::Settled,
            },
        );
        assert!(
            open.is_empty(),
            "turn boundary must clear so a lost ItemCompleted cannot mute forever"
        );
    }
}

/// How long a paneless turn waits for the vendor's first event before it
/// answers without one. Read ONCE per gateway, at construction — the value
/// then lives on [`Gateway::reply_wait`] so every turn path uses the same
/// number and a test can set it directly rather than `set_var` it under every
/// sibling test in this binary (CLI-ENVTEST-1).
fn gateway_reply_wait_duration() -> std::time::Duration {
    const DEFAULT_MS: u64 = 5;
    let ms = std::env::var("PATELE_IM_GATEWAY_REPLY_WAIT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

/// Ceiling on the first-activation tool-face rebuild. Short on purpose: it
/// sits in front of a user's turn, and a vendor that cannot answer a control
/// request this quickly has a bigger problem than a stale MCP client.
const TOOL_FACE_PRIME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn gateway_submit_timeout_duration() -> std::time::Duration {
    const DEFAULT_MS: u64 = 5_000;
    let ms = std::env::var("PATELE_IM_GATEWAY_SUBMIT_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

fn gateway_queue_deadline_duration() -> std::time::Duration {
    const DEFAULT_MS: u64 = 30_000;
    let ms = std::env::var("PATELE_GATEWAY_QUEUE_DEADLINE_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

fn gateway_turn_timeout_duration() -> std::time::Duration {
    // Idle window (v0.8.15): how long a turn may emit NO events at all before
    // the watchdog treats it as stalled. Generous by default — real work runs
    // long single tool calls (builds / test suites) that are silent to the
    // gateway while they execute. A streaming turn resets this on every event,
    // so this only bites genuine hangs. `0` disables the watchdog.
    const DEFAULT_MS: u64 = 300_000;
    let ms = std::env::var("PATELE_IM_GATEWAY_TURN_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

/// Run state on the `/status` card's `📍` line — one vocabulary for every
/// residency, so "released" is a state word next to idle / working / stuck,
/// not a different card.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusRunState {
    Idle,
    Working { elapsed: std::time::Duration },
    Stuck { silent: std::time::Duration },
    Released,
}

impl StatusRunState {
    fn render(&self) -> String {
        match self {
            Self::Idle => "🟢 idle".to_string(),
            Self::Working { elapsed } => format!("🔵 working {}", humanize_dur(*elapsed)),
            Self::Stuck { silent } => format!("🔴 STUCK {} silent", humanize_dur(*silent)),
            Self::Released => "💤 released".to_string(),
        }
    }
}

/// One direct delegated child on the `/status` card.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusChild {
    sid: String,
    vendor: AgentVendor,
    /// `working|idle|stale|stuck` from the shared activity classifier.
    activity: String,
    /// Already truncated for the card; `—` when the child has no title.
    title: String,
}

/// Every fact the IM `/status` card shows — gathered ONCE by
/// [`Gateway::status_card`] and laid out ONCE by [`StatusCard::render`], the
/// single interface behind the reply. A resident and a released session fill
/// the same struct; where a fact comes from is the gatherer's business, and a
/// fact the focus cannot have is simply absent. Every optional block below is
/// keyed on its fact being present, never on residency, so a line added here
/// shows for every state.
#[derive(Debug, Clone)]
struct StatusCard {
    slug: String,
    sid: String,
    title: Option<String>,
    run_state: StatusRunState,
    /// ctx / turn / cost-or-tokens (+ the model, which the identity line shows).
    metrics: patele_harness::TurnStatus,
    vendor: AgentVendor,
    effort: Option<String>,
    /// Empty for a roleless session (the segment is omitted, never `—`).
    role: String,
    /// The project working tree; `None` when the slug is not mapped.
    dir: Option<PathBuf>,
    /// The real vendor `--resume` id; `None` renders `resume —`.
    resume: Option<String>,
    running: Vec<RunningTask>,
    /// What the turn in flight has SAID so far, straight from the adapter's
    /// bounded narration tail. `None` when no turn is running or the channel
    /// cannot report one. The card used to describe a working session in
    /// counters only ("🤖 在跑 …"), never in its own words — so a long turn
    /// read as inexplicable silence (GitHub #206).
    narration: Option<patele_harness::PartialNarration>,
    goal: Option<patele_harness::GoalStatus>,
    /// Recent Stop-hook refusals to end the turn (the harness-reported
    /// `ThreadStatus::stop_hook_blocks`) — why a goal-bound session cannot
    /// finish. `None` when the channel cannot report it.
    stop_hook_blocks: Option<u32>,
    children: Vec<StatusChild>,
    /// Descendants below the direct children, collapsed to a count.
    deeper_descendants: usize,
    /// Other visible sessions in the same project (→ `/sessions`).
    same_project_others: usize,
    /// Projects this chat may see (→ `/projects`).
    visible_projects: usize,
}

impl StatusCard {
    /// The ONLY `/status` layout. Line 1 = where am I (slug/sid + title),
    /// nothing else; line 2 = run state · metrics; line 3 = the harness
    /// identity — harness + model + effort + role kept TOGETHER
    /// (`pi claude-fable-5[1m] · max · cto`, owner layout 2026-08-29) so
    /// the reader sees "who is answering" as one phrase; an unknown effort or
    /// a roleless session simply omits its segment (never a `—`). Then the
    /// project path, the real `--resume` id, and the optional blocks: running
    /// tasks, goal, direct children, the fleet footer. Every
    /// fact once.
    fn render(&self) -> String {
        let mut head = format!("🧭 → {}/{}", self.slug, self.sid);
        if let Some(title) = self.title.as_deref().filter(|title| !title.is_empty()) {
            head.push_str(&format!(
                " 「{}」",
                patele_harness::truncate_status_title(title)
            ));
        }
        // 📍 line = run state · metrics (ctx / turn / cost) — what the session
        // is doing right now.
        let second = format!(
            "{} · {}",
            self.run_state.render(),
            patele_harness::render_status_metrics(&self.metrics)
        );
        let mut identity = match self
            .metrics
            .model
            .as_deref()
            .filter(|model| !model.is_empty())
        {
            Some(model) => format!("{} {model}", vendor_str(self.vendor)),
            None => vendor_str(self.vendor).to_string(),
        };
        if let Some(effort) = self.effort.as_deref().filter(|e| !e.is_empty()) {
            identity.push_str(&format!(" · {effort}"));
        }
        if !self.role.is_empty() {
            identity.push_str(&format!(" · {}", self.role));
        }
        let mut out = format!("{head}\n📍 {second}\n   {identity}");

        // Project working-tree PATH — disambiguates an auto-appended slug
        // (demo2 vs demo): the real dir is unambiguous.
        if let Some(dir) = &self.dir {
            out.push_str(&format!("\n   📁 {}", dir.display()));
        }

        // The REAL `--resume` id (Anthropic session uuid), shown in full so it
        // can be matched against `tmux ls` / `pi --resume`; `—` for a
        // tmux/legacy harness session that carries no stream-json uuid (never fabricated).
        match self.resume.as_deref() {
            Some(uuid) => out.push_str(&format!("\n   resume {uuid}")),
            None => out.push_str("\n   resume —"),
        }

        // Running subagents / background workflows — straight from pi's task
        // lifecycle (NOT a fold). Subagents only exist while a turn is working;
        // background workflows outlive the turn, so an idle session can still
        // show its running workflows here.
        out.push_str(&format_running_tasks(&self.running));

        // What the running turn last SAID (💬) — the one fact that answers
        // "why is it quiet": counters describe the work, the words describe
        // the session (GitHub #206).
        if let Some(latest) = self.narration.as_ref().and_then(format_latest_narration) {
            out.push_str(&format!("\n   💬 {latest}"));
        }

        // Goal (🎯 open / ✅ met) — from the same thread_status the statusline
        // uses — plus WHY a goal-bound turn cannot end: each Stop-hook refusal
        // is recorded, and without this the user has no way to tell a stuck
        // session from a hook that will never let go (GitHub #206).
        let refusals = self.stop_hook_blocks.filter(|blocks| *blocks > 0);
        if let Some(g) = &self.goal {
            let cond = g.condition.trim();
            if !cond.is_empty() {
                let marker = if g.met { "✅" } else { "🎯" };
                let shown: String = if cond.chars().count() > 60 {
                    format!("{}…", cond.chars().take(59).collect::<String>())
                } else {
                    cond.to_string()
                };
                out.push_str(&format!("\n   {marker} {shown}"));
                // A goal the vendor has STOPPED advancing (legacy harness
                // blocked/paused/usage-limited) looks identical to a live one
                // without this — and "the goal is set but nothing is
                // happening" is exactly what the card exists to answer.
                if let Some(state) = g.state.as_deref().filter(|s| !s.is_empty()) {
                    out.push_str(&format!(" · {state}(已停止推进)"));
                }
                if let Some(blocks) = refusals {
                    out.push_str(&format!(
                        " · Stop hook 近 1h 拒停 {blocks} 次,turn 无法结束 → /goal clear"
                    ));
                }
            }
        } else if let Some(blocks) = refusals {
            // A Stop hook with no goal behind it is the user's own hook —
            // report it, but never advertise a `/goal clear` that would fix
            // nothing.
            out.push_str(&format!(
                "\n   🛑 Stop hook 近 1h 拒停 {blocks} 次,turn 无法结束"
            ));
        }

        if !self.children.is_empty() {
            out.push_str("\n   👥 直接子会话:");
            for child in &self.children {
                out.push_str(&format!(
                    "\n      · {} · {} · {} · {}",
                    child.sid,
                    vendor_str(child.vendor),
                    activity_marker(&child.activity),
                    child.title
                ));
            }
            if self.deeper_descendants > 0 {
                out.push_str(&format!(
                    "\n      … 另有 {} 个更深后代",
                    self.deeper_descendants
                ));
            }
        }

        if self.same_project_others > 0 {
            out.push_str(&format!(
                "\n   ↓ 本项目其他 {} 个会话 → /sessions",
                self.same_project_others
            ));
        }
        out.push_str(&format!(
            "\n   ↓ 所有 {} 个项目 → /projects",
            self.visible_projects
        ));
        out
    }
}

/// The one-line `💬` excerpt of what the turn in flight has said so far.
/// `None` when it has said nothing yet (a fact the card simply omits).
///
/// The narration tail is up to [`patele_harness::IN_FLIGHT_NARRATION_MAX_CHARS`]
/// and can be many paragraphs; a phone card gets its END (the part that says
/// what the session is doing NOW) flattened onto one line, with a leading `…`
/// whenever anything was dropped — from the adapter's own cap or from this one.
fn format_latest_narration(narration: &patele_harness::PartialNarration) -> Option<String> {
    const CARD_NARRATION_CHARS: usize = 140;
    let flat = narration
        .text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.is_empty() {
        return None;
    }
    let (tail, dropped) = patele_harness::bounded_tail(&flat, CARD_NARRATION_CHARS);
    let elided = dropped > 0 || narration.truncated();
    Some(if elided { format!("…{tail}") } else { tail })
}

/// Render the `/status` running-task block — pi's own task lifecycle
/// mirrored verbatim (NOT a fold), oldest first (longest-running on top).
/// Empty string when nothing runs. Buckets: subagents (`local_agent`,
/// turn-scoped), workflows (`local_workflow`) and shells (`local_bash`) — the
/// latter two outlive the spawning turn, so an idle session still shows its
/// in-flight `make test` here instead of a bare `🟢 idle`.
///
/// BACKGROUND-NESS IS THE VENDOR'S ANSWER, not a `task_type` guess: pi
/// lists what it actually backgrounded (`RunningTask::backgrounded`, from its
/// `background_tasks_changed` snapshot), and a plain foreground `Bash` call is
/// a `local_bash` task too. Labelling every `local_bash` as `后台任务` told a
/// user debugging an 11-hour silence that a background script was in flight
/// when the turn was simply running a command — and sent them looking in the
/// wrong place (GitHub #206 P4).
fn format_running_tasks(running: &[RunningTask]) -> String {
    if running.is_empty() {
        return String::new();
    }
    let workflows = running
        .iter()
        .filter(|t| t.task_type == "local_workflow")
        .count();
    let shells = running
        .iter()
        .filter(|t| t.task_type == "local_bash")
        .count();
    let backgrounded = running
        .iter()
        .filter(|t| t.task_type == "local_bash" && t.backgrounded)
        .count();
    let fg_shells = shells.saturating_sub(backgrounded);
    let subagents = running.len() - workflows - shells;
    let mut kinds: Vec<String> = Vec::new();
    if subagents > 0 {
        kinds.push(format!("subagent ({subagents})"));
    }
    if workflows > 0 {
        kinds.push(format!("workflow ({workflows})"));
    }
    if backgrounded > 0 {
        kinds.push(format!("后台任务 ({backgrounded})"));
    }
    if fg_shells > 0 {
        kinds.push(format!("命令 ({fg_shells})"));
    }
    let mut out = format!("\n   🤖 在跑 {}:", kinds.join(" + "));
    let mut tasks: Vec<&RunningTask> = running.iter().collect();
    tasks.sort_by_key(|t| t.started);
    for t in tasks {
        let kind = match t.task_type.as_str() {
            "local_workflow" => "workflow",
            "local_bash" if t.backgrounded => "后台",
            "local_bash" => "命令",
            _ if t.kind.is_empty() => "subagent",
            _ => t.kind.as_str(),
        };
        let elapsed = humanize_dur(t.started.elapsed());
        let desc = t.description.trim();
        if desc.is_empty() {
            out.push_str(&format!("\n      · {kind} · {elapsed}"));
        } else {
            let shown: String = if desc.chars().count() > 40 {
                format!("{}…", desc.chars().take(39).collect::<String>())
            } else {
                desc.to_string()
            };
            out.push_str(&format!("\n      · {kind}「{shown}」· {elapsed}"));
        }
    }
    out
}

/// Humanize a [`Duration`](std::time::Duration) for the `/status` card:
/// `45s`, `1m12s`, `6m`, `2h3m`. Compact (no leading-zero noise); seconds are
/// dropped once the span is ≥ 1h to keep the line tidy. Sub-second rounds to
/// `0s`.
fn humanize_dur(d: std::time::Duration) -> String {
    let total = d.as_secs();
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        if m > 0 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else if m > 0 {
        if s > 0 {
            format!("{m}m{s}s")
        } else {
            format!("{m}m")
        }
    } else {
        format!("{s}s")
    }
}

/// The vendor `--resume` id (Anthropic session UUID) carried by a stream-json
/// [`ThreadHandle`], or `None` for a tmux / the legacy harness handle (which has no
/// stream-json uuid). Read from `raw_extras["vendor_uuid"]` — the field both
/// the spawn and resume paths populate, persisted across daemon restarts — so
/// `/status` shows the actual id that `--resume` would use. Filters out an
/// empty string so a blank uuid degrades to `None` (→ `resume —`).
fn thread_vendor_uuid(thread: &ThreadHandle) -> Option<String> {
    thread
        .raw_extras
        .get("vendor_uuid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Outcome of [`Gateway::submit_resolved`] — the one core both user-entry
/// legs (IM `submit_to_current`, web `submit_to_sid`) funnel through. A
/// `/command` runs synchronously (carry its receipt lines); plain text becomes
/// a turn whose answer streams async (carry the turn id + any sink-less drain).
enum SubmitResult {
    /// A `/command` directive ran. Its synchronous reply lines
    /// (`Done`/`Rejected`/`Redirect` receipts; empty when the directive became
    /// a streaming turn or a sink-delivered choice).
    Directive(Vec<String>),
    /// Plain user text submitted as a new turn. `id` is the `TurnId` string
    /// (handed to `agent` for `agent_read{since}`); `drained`
    /// is the sink-less drained answer (empty in production — answers stream).
    Turn { id: String, drained: Vec<String> },
    /// 2026-08-19 (one sid, one body) — the text was QUEUED behind the
    /// session's detached body (alive from before a daemon restart, not
    /// driveable until it exits). `receipt` tells the user so; `id` is the
    /// synthetic `queued-behind-body:<sid>:<n>` handle. The body watcher
    /// drains the queue the moment the rebuilt session is live.
    Queued { receipt: String, id: String },
}

/// Parse a single-line `/command [args]` into a neutral [`Directive`].
/// Returns `None` for non-slash text and for multi-line input (a pasted
/// path / code block that merely starts with `/` is ordinary content, not
/// a command — v0.8.5 §2.1).
fn parse_session_directive(payload: &str) -> Option<Directive> {
    let trimmed = payload.trim();
    if trimmed.contains('\n') {
        return None;
    }
    let rest = trimmed.strip_prefix('/')?;
    let mut it = rest.splitn(2, char::is_whitespace);
    let name = it.next().unwrap_or("").to_string();
    if name.is_empty() {
        return None;
    }
    let args = it.next().unwrap_or("").trim().to_string();
    Some(Directive {
        name,
        args,
        choice: None,
    })
}

/// Compose the pending-interaction key for a (chat, session) pair. Built
/// here (not in `pending`) so that module stays decoupled from `ChatKey`.
fn pending_key(chat: &ChatKey, session_id: &str) -> String {
    format!(
        "{}\u{1}{}\u{1}{}\u{1}{}",
        chat.channel, chat.chat_id, chat.user_id, session_id
    )
}

/// Telegram's hard cap on inline-button `callback_data` (bytes). The nav
/// picker (`project_switch_options` / `session_switch_options`) drops any
/// button whose payload would exceed it; slugs/sids are short, so this only
/// guards a pathological slug and never the common case.
const TELEGRAM_CALLBACK_MAX: usize = 64;

/// Max display columns a session title may occupy inside a `/sessions` switch
/// button label. A longer title is clipped with `…` so one verbose title can't
/// widen every button — the left-align padding aligns all labels to the widest.
const SESSION_BUTTON_TITLE_MAX_COLS: usize = 32;

/// Clip `s` to at most `max_cols` DISPLAY columns, appending `…` on overflow.
/// Column-based (not char count) so a CJK double-width title clips at a stable
/// visual width; the ellipsis reserves one column.
fn truncate_cols(s: &str, max_cols: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if s.width() <= max_cols {
        return s.to_string();
    }
    let budget = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Floor for [`left_align_option_labels`]'s pad target: Telegram renders every
/// option as its OWN full-width single-button row (one button per
/// `inline_keyboard` row — see `TelegramChannel::send`), so its text is
/// centered within the FULL row width, not a column sized to the option set.
/// Padding rows to only the OBSERVED max-in-set (e.g. all bare sids like
/// "s1"/"s2"/"s28") still centers a short block deep in a wide row — visually
/// indistinguishable from plain centering. Padding every label out to at
/// least this many columns pushes that block toward the row's left edge on a
/// typical phone-width chat. Approximate by nature: the bot API exposes no
/// client viewport, so this can undershoot (desktop) or overshoot slightly.
const PICKER_LABEL_MIN_PAD_COLS: usize = 30;

/// Right-pad every picker label to at least the widest row in the SET, or
/// [`PICKER_LABEL_MIN_PAD_COLS`], whichever is larger — so Telegram's
/// centre-aligned button text reads as a LEFT-aligned list (owner req,
/// tg-6955) even when every option in the set is short. Telegram strips
/// ordinary trailing whitespace from button labels, so the pad is U+2800
/// BRAILLE PATTERN BLANK — renders blank, survives the trim, ~1 cell wide.
fn left_align_option_labels(options: &mut [MessageOption]) {
    use unicode_width::UnicodeWidthStr;
    let observed_max = options
        .iter()
        .map(|o| o.label.as_str().width())
        .max()
        .unwrap_or(0);
    let target = observed_max.max(PICKER_LABEL_MIN_PAD_COLS);
    for o in options.iter_mut() {
        for _ in 0..target.saturating_sub(o.label.as_str().width()) {
            o.label.push('\u{2800}');
        }
    }
}

/// Map a harness [`ChoicePrompt`] to channel-local [`MessageOption`]s. The
/// IM callback payload is `"{token}:{idx}"` — short, opaque, within Telegram's
/// 64-byte `callback_data` cap; the IM click resolves by idx (reverse-resolved
/// from the pending registry). v0.8.7 review-fix (R-H1): the stable option `id`
/// is also carried so a tokenless web SSE consumer can resolve the same pending
/// by `{token, selection=id}` (the IM path ignores `id`).
fn to_message_options(prompt: &ChoicePrompt) -> Vec<MessageOption> {
    prompt
        .options
        .iter()
        .enumerate()
        .map(|(i, opt)| MessageOption {
            weight: Default::default(),
            data: format!("{}:{}", prompt.token, i),
            label: opt.label.clone(),
            id: opt.id.clone(),
        })
        .collect()
}

/// Numbered-text rendering of a choice prompt — the universal fallback for
/// channels without buttons, and the sink-less unit-test form.
fn render_choice_text(prompt: &ChoicePrompt) -> String {
    let mut s = prompt.title.clone();
    for (i, opt) in prompt.options.iter().enumerate() {
        s.push_str(&format!("\n{}) {}", i + 1, opt.label));
    }
    s
}

/// Max transcript turns `/history` shows — Telegram's 4096-char message cap
/// bounds a peek; the full history lives in the web console.
const HISTORY_MAX_TURNS: usize = 12;
/// Per-line clip width for user prompts / assistant replies in `/history`.
const HISTORY_LINE_COLS: usize = 60;

/// Render a session's recent transcript for `/history` — the IM twin of the
/// web console's chat-history view. Read-only: it tail-reads `turns.jsonl`
/// and never spawns or mutates, so it answers for a live, released, or
/// stopped session alike (anything with an on-disk `meta.json` + `turns.jsonl`).
/// Bounded to the most recent turns, newest last.
fn render_history(
    sid: &str,
    slug: &str,
    meta: &SessionMeta,
    project_dir: &std::path::Path,
) -> String {
    let turns = patele_harness::execution::turns_mirror::read_all_turns(project_dir, sid)
        .unwrap_or_default();
    let vendor = meta.vendor.wire_name();
    let title = meta.title.as_deref().unwrap_or("(untitled)");
    let mut lines = vec![format!("📜 {sid} · {vendor} · {title} · {slug}")];
    if turns.is_empty() {
        lines.push("（还没有任何对话记录）".to_string());
        return lines.join("\n");
    }
    lines.push(format!("最近 {} 轮:", turns.len().min(HISTORY_MAX_TURNS)));
    for turn in turns.iter().rev().take(HISTORY_MAX_TURNS).rev() {
        if !turn.user.is_empty() {
            lines.push(format!(
                "👤 {}",
                truncate_cols(&turn.user, HISTORY_LINE_COLS)
            ));
        }
        let reply = turn
            .conclusion
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or(turn.assistant.as_str());
        if !reply.is_empty() {
            lines.push(format!("🤖 {}", truncate_cols(reply, HISTORY_LINE_COLS)));
        }
    }
    lines.join("\n")
}

/// Render the `/help` body from [`GATEWAY_COMMANDS`].
fn render_help() -> String {
    // A short, task-grouped list — not the full reference (that is `patele`'s
    // docs and each command's own usage error). Grouped by what a person
    // wants to do; on a channel with buttons `/help` also carries the main
    // menu, so most of this need not be typed at all.
    [
        "常用命令",
        "会话  /new [harness] [model=…] · /use <id> · /list · /status",
        "切换  /model · /thinking · /history [id]",
        "控制  /interrupt · /stop <id> · /rename <标题> · /role <角色>",
        "项目  /project · /cd <项目> · /newproject <slug> <路径>",
        "定时  /inbox",
        "其他命令(如 /compact)会转给当前会话的 agent。",
    ]
    .join("\n")
}

fn parse_inbox_create_args(rest: &str) -> Result<(String, String)> {
    fn take_word(value: &str) -> Option<(&str, &str)> {
        let value = value.trim_start();
        let split = value.find(char::is_whitespace).unwrap_or(value.len());
        let word = &value[..split];
        (!word.is_empty()).then(|| (word, value[split..].trim_start()))
    }

    let (first, after_first) =
        take_word(rest).ok_or_else(|| anyhow!("usage: /inbox <time> <text>"))?;
    let needs_second = first == "今天"
        || first == "明天"
        || (first.len() == 10
            && first.as_bytes().get(4) == Some(&b'-')
            && first.as_bytes().get(7) == Some(&b'-'));
    let (when, text) = if needs_second {
        let (second, body) =
            take_word(after_first).ok_or_else(|| anyhow!("usage: /inbox <time> <text>"))?;
        (format!("{first} {second}"), body)
    } else {
        (first.to_string(), after_first)
    };
    if text.trim().is_empty() {
        return Err(anyhow!("scheduled message text cannot be empty"));
    }
    Ok((when, text.to_string()))
}

/// Split an inbound callback payload `"{token}:{idx}"` (v0.8.5 D3).
fn split_callback(data: &str) -> Option<(String, usize)> {
    let (token, idx) = data.split_once(':')?;
    let idx: usize = idx.parse().ok()?;
    Some((token.to_string(), idx))
}

/// A bare positive integer is a candidate numeric short-reply to a pending
/// choice (resolved only when one is actually outstanding).
fn numeric_choice(text: &str) -> Option<usize> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<usize>().ok().filter(|n| *n >= 1)
}

/// TTL for a pending choice prompt (v0.8.5). Shares its default with the D6
/// hook timeout (10 min); env-overridable for tests.
fn gateway_pending_ttl() -> std::time::Duration {
    const DEFAULT_MS: u64 = 600_000;
    let ms = std::env::var("PATELE_IM_PENDING_TTL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

fn parse_vendor(raw: &str) -> Result<AgentVendor> {
    match raw {
        "pi" => Ok(AgentVendor::Pi),
        other => Err(anyhow!(
            "unknown vendor: {other} (this fork drives pi only)"
        )),
    }
}

/// Everything `/new` resolves before it touches the session spine.
#[derive(Debug, PartialEq, Eq)]
struct NewSessionArgs {
    vendor: AgentVendor,
    role: String,
    permission_mode: PermissionMode,
    protocol: SessionProtocol,
    tuning: SpawnTuning,
}

/// The one-line `/new` syntax, echoed by every parse error so a chat user
/// never has to leave the conversation to find the shape.
const NEW_COMMAND_SYNTAX: &str =
    "/new [pi] [role] [terminal|acp] [model=<id>] [effort=<level>] [mode=<mode>]";

/// Parse the tokens after `/new`.
///
/// Token grammar (all order-free after the leading vendor):
/// - **vendor** — the FIRST token when it names a harness; omitted ⇒ pi
///   (this fork drives pi only).
/// - **`key=value`** — the spawn-tuning facets `model=` / `effort=`
///   (`m=` / `e=` short forms). Matched BEFORE the bare-token arms so a
///   mistyped key (`modle=opus`) surfaces as an error instead of quietly
///   becoming the session's role name.
/// - **flags** — `terminal`/`acp`/`stream-json` (validated, fixed channel).
/// - **the first remaining bare token** — the role. v0.8.18 (owner): NO role
///   token ⇒ **roleless**; no explicit `-` needed. So `/new pi` is roleless,
///   while `/new pi reviewer` is role `reviewer`.
///
/// `model` / `effort` are carried into [`SpawnTuning`] untouched: the vendor
/// owns the verdict on its own value set, and a bad token must come back as
/// the vendor's own spawn error rather than as a session that silently ran at
/// the default. Role defaults to empty; the protocol axis is fixed —
/// a `terminal`/`acp` flag is validated but never changes the channel.
fn parse_new_command_args(args: &[&str]) -> Result<NewSessionArgs> {
    let mut rest = args.iter().copied();
    let vendor = parse_vendor(rest.next().unwrap_or("pi"))?;
    let mut role = String::new();
    let mut role_set = false;
    // The channel is fixed to stream-json: Pi RPC is canonical stream-json at
    // the gateway boundary even though its child wire is Pi's own JSONL
    // protocol. A protocol token in `/new` is validated but never changes it.
    let protocol = SessionProtocol::StreamJson;
    let mut tuning = SpawnTuning::default();
    for tok in rest {
        if let Some((key, value)) = tok.split_once('=') {
            let value = value.trim();
            if value.is_empty() {
                return Err(anyhow!(
                    "/new: `{tok}` has no value — write `{key}=<value>`\nsyntax: {NEW_COMMAND_SYNTAX}"
                ));
            }
            match key {
                "model" | "m" => tuning.model = Some(value.to_string()),
                "effort" | "e" => tuning.effort = Some(value.to_string()),
                "mode" => tuning.mode = Some(value.to_string()),
                other => {
                    return Err(anyhow!(
                        "/new: unknown option `{other}=` (accepts model=<id> / m=, effort=<level> / e=, mode=<mode>)\nsyntax: {NEW_COMMAND_SYNTAX}"
                    ));
                }
            }
            continue;
        }
        match tok {
            "terminal" | "tmux" | "stream-json" | "streamjson" | "stream_json" | "acp" => {
                // Validated for an actionable error, then ignored: the channel
                // is fixed (see `protocol` above).
                let _ = SessionProtocol::parse_opt(Some(tok)).map_err(|e| anyhow!(e))?;
            }
            other if !role_set => {
                role = other.to_string();
                role_set = true;
            }
            other => {
                return Err(anyhow!(
                    "/new: unexpected token `{other}` (role `{role}` was already given)\nsyntax: {NEW_COMMAND_SYNTAX}"
                ));
            }
        }
    }
    Ok(NewSessionArgs {
        vendor,
        role,
        permission_mode: PermissionMode::Skip,
        protocol,
        tuning,
    })
}

/// Resolve a chat-supplied project path: expand a leading `~`, then
/// require the result to be absolute (the daemon's cwd is not a
/// meaningful base for a path typed into a chat / web form).
fn expand_project_path(raw: &str) -> Result<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir()
            .ok_or_else(|| anyhow!("cannot resolve home directory for ~"))?
            .join(rest)
    } else if raw == "~" {
        dirs::home_dir().ok_or_else(|| anyhow!("cannot resolve home directory for ~"))?
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() {
        return Err(anyhow!("项目路径必须是绝对路径(或 ~ 开头): {raw}"));
    }
    Ok(expanded)
}

/// Numeric ordering key for a `s{n}` session id; unparseable ids sort last so
/// session adoption stays deterministic.
fn session_index(id: &str) -> u64 {
    id.strip_prefix('s')
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(u64::MAX)
}

fn event_text(evt: &ThreadEvent) -> Option<String> {
    match evt {
        // Same legacy harness delta-vs-final dedup as `async_event_text`: only the
        // final `ItemCompleted` agent message is a reply. The sync reply
        // path breaks on the first hit, so forwarding a delta here would
        // return a partial fragment instead of the full text.
        ThreadEvent::ItemCompleted { item } => match &item.details {
            ThreadItemDetails::AgentMessage(text) if !text.is_empty() => Some(text.clone()),
            _ => None,
        },
        ThreadEvent::TurnCompleted { turn_id, .. } => Some(format!("turn completed {turn_id}")),
        ThreadEvent::TurnFailed { err, .. } | ThreadEvent::Error(err) => Some(err.message.clone()),
        ThreadEvent::ItemUpdated { .. }
        | ThreadEvent::ThreadStarted { .. }
        | ThreadEvent::TurnStarted { .. }
        | ThreadEvent::ItemStarted { .. } => None,
    }
}

#[cfg(test)]
#[path = "gateway/tests.rs"]
mod tests;
